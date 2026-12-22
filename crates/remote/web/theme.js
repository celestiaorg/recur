// Runs before the first paint. The palette's bar color also colors the browser's own chrome.
{
  const root = document.documentElement;
  const meta = document.querySelector('meta[name="theme-color"]');
  const tint = () => { meta.content = getComputedStyle(root).getPropertyValue("--titlebar").trim(); };
  globalThis.applyTheme = (key) => {
    if (key) root.dataset.theme = key;
    else delete root.dataset.theme;
    tint();
  };
  globalThis.applyTheme(localStorage.getItem("recur.theme"));
  matchMedia("(prefers-color-scheme: dark)").addEventListener("change", tint);
}
