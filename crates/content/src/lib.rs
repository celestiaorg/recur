//! Rich content shared by the chat, PR, artifact and file views: sanitized markdown (comrak +
//! ammonia), streaming markdown, Mermaid diagrams, PDF pages, file previews with
//! find, the image lightbox and the browser page.

pub mod browser;
#[cfg(target_os = "linux")]
mod browser_gtk;
pub mod browser_shot;
pub mod dom;
pub mod emoji;
pub mod html;
#[cfg(target_os = "linux")]
pub mod html_gtk;
#[cfg(all(target_os = "linux", recur_wpe))]
pub mod html_wpe;
pub mod image_menu;
pub mod images;
pub mod js;
pub mod lightbox;
pub mod links;
pub mod markdown;
pub mod mermaid;
pub mod pdf;
pub mod preview;
pub mod render;
pub mod sanitize_lsp;
pub mod streaming;
pub mod svg;
pub mod video;
pub mod view;
pub mod webhost;

pub use browser::{BrowserEvent, BrowserPage, BrowserState};
pub use html::{HtmlPreview, HtmlPreviewEvent};
pub use images::{ImageLoader, set_image_loader};
pub use lightbox::{AttachmentLightbox, LightboxEvent};
pub use mermaid::MermaidPreview;
pub use pdf::PdfPreview;
pub use preview::view::{FilePreview, FilePreviewEvent, SharedScroll};
pub use render::style::{MarkdownClass, Sheet};
pub use streaming::StreamingMarkdown;
pub use view::{MarkdownEvent, MarkdownView};
