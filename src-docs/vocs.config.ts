import { defineConfig } from "vocs/config";

const baseUrl = process.env.DOCS_URL ?? "https://recur.build/docs";
const basePath = new URL(baseUrl).pathname;

export default defineConfig({
  title: "Recur Docs",
  description:
    "User docs for Recur: AI coding workspaces, providers, reviews, workflows, and schedules.",
  baseUrl,
  basePath,
  renderStrategy: "full-static",
  accentColor: "light-dark(#d4634a, #e07a5f)",
  colorScheme: "light dark",
  iconUrl: `${basePath}/recur-icon.png`,
  logoUrl: `${basePath}/recur-icon.png`,
  codeHighlight: {
    themes: {
      light: "github-light",
      dark: "github-dark",
    },
  },
  topNav: [
    { text: "Product", link: "https://recur.build" },
    { text: "Download", link: "https://recur.build/#download" },
  ],
  socials: [
    { icon: "github", link: "https://github.com/celestiaorg/recur" },
    { icon: "x", link: "https://x.com/recur_build" },
    { icon: "telegram", link: "https://t.me/recur_build" },
  ],
  sidebar: [
    {
      text: "Start",
      items: [
        { text: "Introduction", link: "/" },
        { text: "Install", link: "/getting-started/install" },
        { text: "Your first workspace", link: "/getting-started/first-workspace" },
        { text: "How we work", link: "/getting-started/how-we-work" },
      ],
    },
    {
      text: "Concepts",
      items: [
        { text: "Workflows", link: "/concepts/workflows" },
        { text: "Workspaces", link: "/concepts/workspaces" },
        { text: "Project config", link: "/concepts/project-toml" },
        { text: "Chat context", link: "/concepts/chat-context" },
        { text: "Chat modes", link: "/concepts/modes" },
        { text: "Review & checkpoints", link: "/concepts/review" },
        { text: "Pull requests", link: "/concepts/pull-requests" },
        { text: "Issues", link: "/concepts/issues" },
        { text: "Inbox", link: "/concepts/inbox" },
        { text: "Schedules", link: "/concepts/schedules" },
        { text: "Insights", link: "/concepts/insights" },
        { text: "Background work", link: "/concepts/background" },
        { text: "Other machines", link: "/concepts/machines" },
        { text: "Sandboxes", link: "/concepts/sandboxes" },
        { text: "Recur on your phone", link: "/concepts/phone" },
      ],
    },
    {
      text: "Bundles",
      items: [
        { text: "Overview", link: "/bundles" },
        { text: "Create a bundle", link: "/bundles/create" },
        { text: "Manifest", link: "/bundles/manifest" },
        { text: "TypeScript macros", link: "/bundles/typescript" },
        { text: "Shebang commands", link: "/bundles/shebang" },
        { text: "Chat prompts", link: "/bundles/prompts" },
        { text: "Workflows, roles & policies", link: "/bundles/workflows" },
        { text: "Output & save hooks", link: "/bundles/output" },
        { text: "Testing & CLI", link: "/bundles/testing" },
      ],
    },
    {
      text: "Skills",
      items: [
        { text: "Agent skills", link: "/reference/skills" },
      ],
    },
    {
      text: "Reference",
      items: [
        { text: "Providers", link: "/reference/agents" },
        { text: "Integrations & MCP", link: "/reference/integrations" },
        { text: "Settings", link: "/reference/settings" },
        { text: "Themes", link: "/reference/themes" },
        { text: "Keyboard shortcuts", link: "/reference/shortcuts" },
        { text: "Troubleshooting", link: "/reference/troubleshooting" },
        { text: "Changelog", link: "/changelog" },
      ],
    },
  ],
});
