/** The page's copy, links and download target. */
import { highlightToml } from "./toml";

export const wordmark = "/images/recur-wordmark.png";
export const icon = "/images/recur-icon.png";
export const downloads =
  import.meta.env.VITE_DOWNLOADS_URL ||
  "https://github.com/celestiaorg/recur/releases/latest/download";
export const github = "https://github.com/celestiaorg/recur";
export const x = "https://x.com/recur_build";
export const telegram = "https://t.me/recur_build";
export const linuxBuilds = [
  { arch: "amd64", label: "x64" },
  { arch: "arm64", label: "arm64" },
];
export const linuxFormats = ["deb", "rpm", "pkg.tar.zst", "tar.gz"];
const ua = navigator.userAgent;
const onLinux = /Linux/.test(ua) && !/Android/.test(ua);
const linuxFormat = /Fedora|Red Hat|CentOS|SUSE|Mageia/i.test(ua)
  ? "rpm"
  : "deb";
// Chromium freezes the UA to x86_64, so ask Client Hints for the real arch.
let linuxArch = $state(/aarch64|arm64|armv8/i.test(ua) ? "arm64" : "amd64");
if (onLinux)
  navigator.userAgentData
    ?.getHighEntropyValues(["architecture"])
    .then(({ architecture }) => {
      if (architecture === "arm") linuxArch = "arm64";
    });
export const visitor = {
  get download() {
    return onLinux
      ? `${downloads}/Recur-linux-${linuxArch}.${linuxFormat}`
      : `${downloads}/Recur-macos-universal.dmg`;
  },
};
export const downloadLabel = onLinux
  ? `Download .${linuxFormat} for Linux`
  : "Download for Mac";
export const docs = "/docs/";

export type Screen =
  | "loop"
  | "inbox"
  | "workspace-pr"
  | "pull-request"
  | "changes"
  | "uncommitted"
  | "background"
  | "schedules"
  | "issues"
  | "insights"
  | "workspace"
  | "pull-requests"
  | "inbox-answered"
  | "inbox-passkey"
  | "inbox-checkout"
  | "inbox-dark-mode"
  | "inbox-recovery"
  | "inbox-session"
  | "inbox-webhook"
  | "inbox-idempotency";
export const screens: { label: string; screen: Screen; caption: string }[] = [
  {
    label: "Inbox",
    screen: "inbox",
    caption:
      "See which tasks need you. Answer a question, approve a plan, or merge a pull request right from the Inbox.",
  },
  {
    label: "Autopilot",
    screen: "loop",
    caption:
      "Watch agents work on separate branches. Each branch merges back as soon as it passes review.",
  },
  {
    label: "Pull request",
    screen: "workspace-pr",
    caption:
      "Check the diff and CI results beside the original conversation. Ask the same agent to make a fix.",
  },
  {
    label: "PR review",
    screen: "pull-request",
    caption:
      "Review a PR from outside Recur with an agent. Choose which findings to post as review comments.",
  },
  {
    label: "Diff",
    screen: "changes",
    caption:
      "Compare your branch with its base and leave comments on specific lines before you push.",
  },
  {
    label: "Commit",
    screen: "uncommitted",
    caption:
      "Fix a line as you read the diff, then choose which files to commit.",
  },
  {
    label: "Background",
    screen: "background",
    caption:
      "Leave a long test run in the background. When it finishes, the agent gets the exit code and the last lines of output.",
  },
  {
    label: "Schedules",
    screen: "schedules",
    caption:
      "Run a security review every week or trigger a task each time a command prints a line. Each run gets a fresh workspace.",
  },
  {
    label: "Issues",
    screen: "issues",
    caption:
      "Start a task straight from a GitHub or Linear issue. Jump back to its workspace from the issue list.",
  },
  {
    label: "Insights",
    screen: "insights",
    caption:
      "See how much time agents spent working, where they got stuck, and how long they waited for an answer.",
  },
  {
    label: "Workspace",
    screen: "workspace",
    caption:
      "Keep coding on your branch while an agent works in its own Git worktree. Read the code beside the chat.",
  },
  {
    label: "Pull requests",
    screen: "pull-requests",
    caption:
      "Find the PRs that need your attention across all your repos, including ones opened outside Recur.",
  },
];

export const loopExample = highlightToml(`# ~/.recur/bundles/Team/bundle.toml
[[role]]
id = "team.roles.api-reviewer"
name = "API reviewer"
code = "AR"
mode = "review"
prompt = "File a finding for each breaking change."

[[workflow]]
id = "team.workflows.api-change"
name = "API change"
conductor = "recur.roles.maestro"
entry = "build"

[[workflow.phase]]
id = "build"
uses = "converge"
next = "check"

[workflow.phase.roles]
implementer = "recur.roles.coder"
reviewer = "team.roles.api-reviewer"

[[workflow.phase]]
id = "check"
uses = "run"
command = "mise run check"
on_reject = "build"
next = "pr"

[[workflow.phase]]
id = "pr"
uses = "ensure_pr"`);
