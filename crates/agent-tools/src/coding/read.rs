use base64::Engine as _;
use hayro::hayro_interpret::font::Glyph;
use hayro::hayro_interpret::hayro_cmap::BfString;
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, GlyphDrawMode, Image, InterpreterCache,
    InterpreterSettings, Paint, PathDrawMode, SoftMask, TransformExt, interpret_page,
};
use hayro::hayro_syntax::page::Page;
use hayro::hayro_syntax::{LoadPdfError, Pdf};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{RenderCache, RenderSettings};
use kurbo::{Affine, BezPath, Rect, Shape as _};

use super::{MAX_READ_LINES, clip_line, is_binary, note_seen};
use crate::json::{Obj, Shape, Ty, field, unmarshal};
use crate::path::{read_file, resolve_path};
use crate::tool::{Block, Call, Tool, ToolError};

/// The API takes images up to 5 MB once base64-encoded.
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024 / 4 * 3;

/// Claude's API scales images down past either bound, so pages render no larger.
const MAX_EDGE_PX: f32 = 1568.0;
const MAX_PIXELS: f32 = 1_200_000.0;
const MAX_PDF_PAGES: usize = 20;
const MAX_PDF_PAGES_UNASKED: usize = 10;

const SCHEMA: &str = r#"{"type":"object","properties":{"file_path":{"type":"string"},"offset":{"type":"integer"},"limit":{"type":"integer"},"pages":{"type":"string"}},"required":["file_path"]}"#;

static IN: Shape = Shape::anon(&[
    field("file_path", Ty::Str),
    field("offset", Ty::Int),
    field("limit", Ty::Int),
    field("pages", Ty::Str),
]);

pub struct ReadTool;

#[async_trait::async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &'static str {
        "Read"
    }

    fn description(&self) -> &'static str {
        "Read a file from the worktree. Returns cat -n format. Optional offset (1-based) and limit (default 2000 lines). Shows PNG, JPEG, GIF, WebP and PDF; pages (\"3\" or \"1-5\", at most 20) is required for PDFs over 10 pages."
    }

    fn schema(&self) -> String {
        SCHEMA.into()
    }

    async fn execute_blocks(&self, c: Call) -> Result<Vec<Block>, ToolError> {
        let a =
            unmarshal(&c.args, &IN).map_err(|e| ToolError(format!("invalid Read args: {e}")))?;
        let abs = resolve_path(&c.worktree, a.str("file_path"))?;
        let Some(mime) = image_mime(&abs) else {
            let data = read_file(&abs)?;
            note_seen(&c.session_id, &abs);
            if !data.starts_with(b"%PDF-") && !abs.to_ascii_lowercase().ends_with(".pdf") {
                return text(&a, &data).map(|t| vec![Block::Text(t)]);
            }
            let pages = a.str("pages").to_string();
            return tokio::task::spawn_blocking(move || pdf_pages(data, &pages))
                .await
                .map_err(|_| ToolError("could not render this PDF".into()))?;
        };
        let data = read_file(&abs)?;
        if data.len() > MAX_IMAGE_BYTES {
            return Err(format!(
                "image is {} bytes; Read shows images up to {MAX_IMAGE_BYTES}",
                data.len()
            )
            .into());
        }
        note_seen(&c.session_id, &abs);
        Ok(vec![Block::Image {
            mime: mime.into(),
            base64: base64::engine::general_purpose::STANDARD.encode(data),
        }])
    }

    async fn execute(&self, c: Call) -> Result<String, ToolError> {
        let a =
            unmarshal(&c.args, &IN).map_err(|e| ToolError(format!("invalid Read args: {e}")))?;
        let abs = resolve_path(&c.worktree, a.str("file_path"))?;
        let data = read_file(&abs)?;
        note_seen(&c.session_id, &abs);
        text(&a, &data)
    }
}

fn text(a: &Obj, data: &[u8]) -> Result<String, ToolError> {
    if is_binary(data) {
        return Err("binary file".into());
    }
    let offset = a.int("offset").max(1);
    let limit = match a.int("limit") {
        n if n <= 0 => MAX_READ_LINES as i64,
        n => n,
    };
    let text = String::from_utf8_lossy(data).into_owned();
    let mut lines: Vec<&str> = text.split('\n').collect();
    // Split leaves a trailing empty element when the file ends in newline.
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let n = lines.len() as i64;
    if offset > n + 1 {
        return Err(format!("offset {offset} is past end of file ({n} lines)").into());
    }
    // Wrapping int arithmetic: a huge limit wraps.
    let end = (offset - 1).wrapping_add(limit).min(n);
    let mut b = String::new();
    for i in (offset - 1)..end.max(offset - 1) {
        b.push_str(&format!("{}\t{}\n", i + 1, clip_line(lines[i as usize])));
    }
    if end < n {
        b.push_str(&format!(
            "\n<response clipped: showing lines {offset}–{end} of {n}>\n"
        ));
    }
    if b.is_empty() {
        return Ok("<empty file>\n".into());
    }
    Ok(b)
}

/// `pages` of a PDF after a line naming them: each page's text, then the page
/// rendered to PNG, as the Anthropic API gives a model a PDF document block.
fn pdf_pages(data: Vec<u8>, pages: &str) -> Result<Vec<Block>, ToolError> {
    let pdf = Pdf::new(data).map_err(|e| match e {
        LoadPdfError::Decryption(_) => ToolError("PDF is encrypted".into()),
        LoadPdfError::Invalid => ToolError("not a readable PDF".into()),
    })?;
    let all = pdf.pages();
    let n = all.len();
    let range = page_range(pages, n)?;
    let shown = match (range.start + 1, range.end) {
        (a, b) if a == b => format!("Page {a} of {n}."),
        (a, b) => format!("Pages {a}-{b} of {n}."),
    };
    let mut out = vec![Block::Text(shown)];
    let cache = RenderCache::new();
    for i in range {
        let page = &all[i];
        let text = page_text(page);
        if !text.is_empty() {
            out.push(Block::Text(format!("Page {}:\n{text}", i + 1)));
        }
        let (w, h) = page.render_dimensions();
        let scale = (MAX_EDGE_PX / w.max(h)).min((MAX_PIXELS / (w * h)).sqrt());
        let settings = RenderSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
            ..Default::default()
        };
        let png = hayro::render(page, &cache, &InterpreterSettings::default(), &settings)
            .into_png()
            .map_err(|e| format!("page {}: {e}", i + 1))?;
        if png.len() > MAX_IMAGE_BYTES {
            return Err(format!(
                "page {} is {} bytes as an image; Read shows images up to {MAX_IMAGE_BYTES}",
                i + 1,
                png.len()
            )
            .into());
        }
        out.push(Block::Image {
            mime: "image/png".into(),
            base64: base64::engine::general_purpose::STANDARD.encode(png),
        });
    }
    Ok(out)
}

/// A page's text in reading lines, or empty when it has no text layer.
fn page_text(page: &Page<'_>) -> String {
    let (w, h) = page.render_dimensions();
    let cache = InterpreterCache::new();
    let mut ctx = Context::new(
        page.initial_transform(true).to_kurbo(),
        Rect::new(0.0, 0.0, w.into(), h.into()),
        &cache,
        page.xref(),
        InterpreterSettings::default(),
    );
    let mut glyphs = Glyphs(Vec::new());
    interpret_page(page, &mut ctx, &mut glyphs);
    let mut out = String::new();
    let mut prev: Option<Rect> = None;
    for (text, r) in glyphs.0 {
        if text.trim().is_empty() {
            if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                out.push(' ');
            }
            continue;
        }
        if let Some(p) = prev {
            let line_h = r.height().max(p.height()).max(1.0);
            if (r.center().y - p.center().y).abs() > line_h * 0.6 {
                out.truncate(out.trim_end().len());
                out.push('\n');
            } else if r.x0 - p.x1 > line_h * 0.3 && !out.ends_with(char::is_whitespace) {
                out.push(' ');
            }
        }
        out.push_str(&text);
        prev = Some(r);
    }
    out.trim().to_string()
}

/// Each glyph's text and its box on the page, in draw order.
struct Glyphs(Vec<(String, Rect)>);

impl<'a> Device<'a> for Glyphs {
    fn set_soft_mask(&mut self, _: Option<SoftMask<'a>>) {}
    fn set_blend_mode(&mut self, _: BlendMode) {}
    fn draw_path(&mut self, _: &BezPath, _: Affine, _: &Paint<'a>, _: &PathDrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_image(&mut self, _: Image<'a, '_>, _: Affine) {}
    fn pop_clip_path(&mut self) {}
    fn pop_transparency_group(&mut self) {}

    fn draw_glyph(
        &mut self,
        glyph: &Glyph<'a>,
        transform: Affine,
        glyph_transform: Affine,
        _: &Paint<'a>,
        _: &GlyphDrawMode,
    ) {
        let text = match glyph.as_unicode() {
            Some(BfString::Char(c)) => c.to_string(),
            Some(BfString::String(s)) => s,
            None => return,
        };
        let m = transform * glyph_transform;
        let rect = match glyph {
            Glyph::Outline(o) => m.transform_rect_bbox(o.outline().bounding_box()),
            Glyph::Type3(_) => Rect::from_origin_size(m.translation().to_point(), (0.0, 0.0)),
        };
        self.0.push((text, rect));
    }
}

/// The 0-based pages `spec` ("3" or "1-5", 1-based) names in a PDF of `n`.
fn page_range(spec: &str, n: usize) -> Result<std::ops::Range<usize>, ToolError> {
    if n == 0 {
        return Err("PDF has no pages".into());
    }
    let spec = spec.trim();
    if spec.is_empty() {
        if n > MAX_PDF_PAGES_UNASKED {
            return Err(format!(
                "PDF has {n} pages; pass pages (e.g. \"1-5\", at most {MAX_PDF_PAGES}) to read it"
            )
            .into());
        }
        return Ok(0..n);
    }
    let bad = || {
        ToolError(format!(
            "pages \"{spec}\" is not a page or range like \"3\" or \"1-5\""
        ))
    };
    let (a, b) = spec.split_once('-').unwrap_or((spec, spec));
    let first: usize = a.trim().parse().map_err(|_| bad())?;
    let last: usize = b.trim().parse().map_err(|_| bad())?;
    if first == 0 || last < first {
        return Err(bad());
    }
    if last - first >= MAX_PDF_PAGES {
        return Err(format!(
            "pages \"{spec}\" is {} pages; Read shows at most {MAX_PDF_PAGES} at a time",
            last - first + 1
        )
        .into());
    }
    if first > n {
        return Err(format!("pages \"{spec}\" is past the end: the PDF has {n} pages").into());
    }
    Ok(first - 1..last.min(n))
}

/// The image type Read shows `path` as, by extension.
fn image_mime(path: &str) -> Option<&'static str> {
    let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}
