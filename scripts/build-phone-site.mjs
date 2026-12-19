// Builds the phone page as Recur's website serves it at /pair/ (docs/remote.md, Phone page): the
// files the host embeds, as crates/remote/src/server/web.rs lists them, and recur-phone-link
// compiled to wasm. Task: mise run site:phone. OUT=<dir> writes elsewhere than src-web/dist/pair.
//
// ring, under iroh, compiles C for wasm32: Apple's clang cannot, so on macOS set
// CC_wasm32_unknown_unknown to a full LLVM clang (brew install llvm).
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const root = new URL("..", import.meta.url).pathname;
const out = process.env.OUT || join(root, "src-web/dist/pair");
const server = join(root, "crates/remote/src/server");
const web = readFileSync(join(server, "web.rs"), "utf8");

function run(cmd, args, env = {}) {
  const r = spawnSync(cmd, args, { cwd: root, stdio: "inherit", env: { ...process.env, ...env } });
  if (r.status !== 0) throw new Error(`${cmd} ${args.join(" ")} failed`);
}

// ---- the wasm ----

const lock = readFileSync(join(root, "Cargo.lock"), "utf8");
const bindgen = lock.match(/name = "wasm-bindgen"\nversion = "([^"]+)"/)[1];
const target = process.env.CARGO_TARGET_DIR || join(root, "target");
spawnSync("rustup", ["target", "add", "wasm32-unknown-unknown"], { stdio: "ignore" });
const brewClang = "/opt/homebrew/opt/llvm/bin/clang";
const cc = process.platform === "darwin" && !process.env.CC_wasm32_unknown_unknown && existsSync(brewClang)
  ? { CC_wasm32_unknown_unknown: brewClang, AR_wasm32_unknown_unknown: "/opt/homebrew/opt/llvm/bin/llvm-ar" }
  : {};
if (process.platform === "darwin" && !process.env.CC_wasm32_unknown_unknown && !cc.CC_wasm32_unknown_unknown) {
  console.error("Apple's clang cannot compile ring's C for wasm32. Run `brew install llvm`, or set CC_wasm32_unknown_unknown to a full LLVM clang.");
  process.exit(1);
}
run("cargo", ["build", "-q", "-p", "recur-phone-link", "--profile", "wasm", "--target", "wasm32-unknown-unknown"], {
  RUSTFLAGS: '--cfg getrandom_backend="wasm_js"',
  ...cc,
});
// After the build: mbx prunes target/ to a dangling link that cargo build recreates and cargo install does not.
const tools = join(target, "tools");
const cli = join(tools, "bin/wasm-bindgen");
const have = spawnSync(cli, ["--version"], { encoding: "utf8" }).stdout?.trim();
if (have !== `wasm-bindgen ${bindgen}`) {
  run("cargo", ["install", "-q", "wasm-bindgen-cli", "--version", bindgen, "--locked", "--root", tools]);
}
const wasm = mkdtempSync(join(tmpdir(), "recur-phone-wasm-"));
run(cli, [
  join(target, "wasm32-unknown-unknown/wasm/recur_phone_link.wasm"),
  "--target", "web", "--no-typescript", "--remove-name-section", "--remove-producers-section", "--out-name", "phone_link", "--out-dir", wasm,
]);

// ---- the page ----

/** `"name", kind, "path";` lines of `FILES`, read from where the host's are. */
const files = [...web.matchAll(/^\s*"([^"]+)", [^,]+, "([^"]+)";$/gm)].map(([, name, path]) => [name, readFileSync(join(server, path))]);
const block = web.slice(web.indexOf("icons! {"), web.indexOf("};", web.indexOf("icons! {")));
let sprite = '<svg xmlns="http://www.w3.org/2000/svg">';
for (const [, path] of block.matchAll(/"([^"]+)"/g)) {
  const svg = readFileSync(join(root, "crates/ui/assets/icons", `${path}.svg`), "utf8").trim();
  const body = svg.startsWith("<svg") && svg.endsWith("</svg>") ? svg.slice(4, -6) : "";
  sprite += `<symbol id="${path.split("/").pop()}"${body}</symbol>`;
}
files.push(["icons.svg", Buffer.from(`${sprite}</svg>`)]);
for (const name of readdirSync(wasm)) files.push([name, readFileSync(join(wasm, name))]);

const hash = createHash("sha256");
for (const [name, body] of files) hash.update(name).update(body);
const pages = ["index.html", "sw.js", "manifest.webmanifest"].map((n) => [n, readFileSync(join(root, "crates/remote/web", n), "utf8")]);
for (const [, text] of pages) hash.update(text);
const v = hash.digest("hex").slice(0, 16);

// GitHub Pages sets no headers, so the policy is a meta tag: the host's, plus wasm and the relays.
const csp = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data:; "
  + "font-src 'self'; connect-src 'self' https: wss:; manifest-src 'self'; worker-src 'self'; base-uri 'none'; "
  + "form-action 'none'; frame-src 'self'; require-trusted-types-for 'script'; trusted-types recur";

rmSync(out, { recursive: true, force: true });
mkdirSync(join(out, "a", v), { recursive: true });
for (const [name, body] of files) writeFileSync(join(out, "a", v, name), body);
for (const [name, text] of pages) {
  let page = text.replaceAll("{{v}}", v);
  if (name === "index.html") {
    page = page
      .replace(`data-version="${v}"`, `data-version="${v}" data-site`)
      .replace("<meta charset=\"utf-8\">", `<meta charset="utf-8">\n<meta http-equiv="Content-Security-Policy" content="${csp}">\n<meta name="referrer" content="no-referrer">`);
  }
  writeFileSync(join(out, name), page);
}
rmSync(wasm, { recursive: true, force: true });
console.log(`phone page in ${out}`);
