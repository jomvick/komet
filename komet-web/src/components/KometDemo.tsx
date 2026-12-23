"use client";

import { useState, type FormEvent } from "react";
import {
  ArrowLeft,
  ArrowRight,
  ArrowUp,
  Check,
  ChevronDown,
  Circle,
  Folder,
  GitBranch,
  MessageSquare,
  PanelLeft,
  PanelRight,
  Plus,
  Search,
  Settings,
  Terminal,
  Zap,
} from "lucide-react";

type TerminalLine = {
  text: string;
  tone?: "command" | "muted" | "success" | "warning" | "info";
};

type DemoSession = {
  id: string;
  title: string;
  agent: string;
  branch: string;
  checkpoints: number;
  prompt: string;
  activity: string;
  reply: string;
  followUp: string;
  terminal: TerminalLine[];
};

const sessions: DemoSession[] = [
  {
    id: "greeting",
    title: "Greeting Opening Coding Session",
    agent: "Auto",
    branch: "main",
    checkpoints: 4,
    prompt:
      "Can you check why requests from 127.0.0.1 are blocked by the local Next.js dev server?",
    activity: "Ran 5 commands · read 8 files · called 3 tools",
    reply:
      "The page compiles and returns 200. The warnings are for Next.js resources requested through 127.0.0.1; the dev server is rejecting that origin, not the page itself.",
    followUp:
      "I’ll add the preview host to allowedDevOrigins, restart the dev server, then confirm the chunks load successfully.",
    terminal: [
      { text: "$ npm run dev -- --hostname 0.0.0.0", tone: "command" },
      { text: "▲ Next.js 16.3.2" },
      { text: "- Local:    http://localhost:3000", tone: "muted" },
      { text: "- Network:  http://127.0.0.1:3000", tone: "muted" },
      { text: "✓ Ready in 674ms", tone: "success" },
      { text: "" },
      { text: "// next.config.js", tone: "muted" },
      { text: "module.exports = {" },
      { text: "  allowedDevOrigins: ['127.0.0.1']," },
      { text: "}" },
      { text: "" },
      {
        text: "⚠ Blocked cross-origin request to Next.js dev resource",
        tone: "warning",
      },
      {
        text: "Cross-origin access is blocked by default for safety.",
        tone: "warning",
      },
      { text: "" },
      { text: "✓ Compiled in 545ms", tone: "success" },
      { text: "GET / 200 in 124ms", tone: "info" },
      { text: "GET / 200 in 221ms", tone: "info" },
    ],
  },
  {
    id: "auth",
    title: "Refactor auth middleware",
    agent: "Claude Code",
    branch: "auth/session-store",
    checkpoints: 4,
    prompt:
      "Move auth middleware to the shared session store. Keep refresh behavior backwards compatible.",
    activity: "Ran 8 tests · edited 2 files · checkpoint saved",
    reply:
      "The middleware now reads sessions through the shared store. Refresh tokens keep their existing fallback, and the focused auth tests pass.",
    followUp:
      "I’ll check the refresh-token edge case and add it to the focused middleware test.",
    terminal: [
      { text: "$ cargo test -p komet-engine auth", tone: "command" },
      { text: "   Compiling komet-engine v1.3.11" },
      { text: "    Finished `test` profile in 2.4s", tone: "success" },
      { text: "     Running unittests src/lib.rs" },
      { text: "test auth::refresh_keeps_session ... ok", tone: "success" },
      { text: "test auth::missing_token_is_rejected ... ok", tone: "success" },
      { text: "" },
      { text: "test result: ok. 8 passed; 0 failed", tone: "success" },
    ],
  },
  {
    id: "sync",
    title: "Retry failed sync batches",
    agent: "Codex",
    branch: "sync/retry-batches",
    checkpoints: 3,
    prompt:
      "Add bounded retries to sync batch uploads and keep the final error visible.",
    activity: "Ran 6 tests · edited batch.rs · checkpoint saved",
    reply:
      "Uploads now retry transient failures with a short backoff. Permanent errors still surface immediately, and the retry limit is covered by tests.",
    followUp:
      "I’ll add a test for a server that stays unavailable through the final retry.",
    terminal: [
      { text: "$ cargo test -p komet-sync batch", tone: "command" },
      { text: "   Compiling komet-sync v1.3.11" },
      { text: "    Finished `test` profile in 1.8s", tone: "success" },
      { text: "test batch::retries_transient_errors ... ok", tone: "success" },
      { text: "test batch::returns_final_error ... ok", tone: "success" },
      { text: "" },
      { text: "test result: ok. 6 passed; 0 failed", tone: "success" },
    ],
  },
];

const navigation = [
  { label: "New session", Icon: Plus },
  { label: "Automations", Icon: Zap },
  { label: "Customize", Icon: Settings },
];

export default function KometDemo() {
  const [selectedId, setSelectedId] = useState(sessions[0].id);
  const [showTerminal, setShowTerminal] = useState(true);
  const [showCheckpoints, setShowCheckpoints] = useState(false);
  const [input, setInput] = useState("");
  const [followUps, setFollowUps] = useState<
    { sessionId: string; text: string }[]
  >([]);
  const session = sessions.find(({ id }) => id === selectedId) ?? sessions[0];
  const sessionFollowUps = followUps.filter(
    ({ sessionId }) => sessionId === session.id,
  );

  function sendPrompt(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const text = input.trim();
    if (!text) return;
    setFollowUps((current) => [...current, { sessionId: session.id, text }]);
    setInput("");
  }

  return (
    <div
      aria-label="Interactive Komet demo with sample sessions"
      className="relative flex aspect-[1.82] min-h-[680px] w-full overflow-hidden rounded-xl border border-white/15 bg-[#111114] text-left text-[13px] text-[#dedee3] shadow-[0_30px_90px_-20px_rgba(0,0,0,0.9),0_0_0_1px_rgba(255,255,255,0.04)_inset] max-[640px]:aspect-auto max-[640px]:min-h-[620px]"
    >
      <div className="flex min-h-0 w-full flex-col">
        <header className="flex h-11 shrink-0 items-center gap-3 border-b border-white/[0.08] bg-[#19191d] px-3">
          <div className="flex shrink-0 items-center gap-2 text-white/55">
            <PanelLeft size={16} />
            <ArrowLeft size={15} />
            <ArrowRight size={15} className="hidden sm:block" />
            <Search size={15} className="hidden sm:block" />
          </div>
          <div className="flex min-w-0 flex-1 items-center gap-2 text-[12px]">
            <span className="hidden text-white/45 sm:inline">komet</span>
            <span className="hidden text-white/25 sm:inline">/</span>
            <Check size={14} className="shrink-0 text-emerald-300" />
            <select
              aria-label="Select demo session"
              value={session.id}
              onChange={(event) => setSelectedId(event.target.value)}
              className="max-w-[190px] truncate bg-transparent text-[11px] text-white/85 outline-none sm:hidden"
            >
              {sessions.map((item) => (
                <option key={item.id} value={item.id}>
                  {item.title}
                </option>
              ))}
            </select>
            <span className="hidden truncate text-white/85 sm:inline">
              {session.title}
            </span>
          </div>
          <div className="hidden min-w-0 items-center gap-1 rounded-md border border-white/10 bg-white/[0.04] px-2.5 py-1 text-[11px] text-white/70 sm:flex">
            <Terminal size={13} />
            <span className="max-w-[120px] truncate">komet-web</span>
            <ChevronDown size={12} className="text-white/35" />
          </div>
          <button
            type="button"
            aria-label="Toggle terminal panel"
            aria-expanded={showTerminal}
            onClick={() => setShowTerminal((shown) => !shown)}
            className="hidden rounded-md p-1.5 text-white/50 transition-colors hover:bg-white/[0.07] hover:text-white/80 lg:block"
          >
            <PanelRight size={15} />
          </button>
          <div className="hidden shrink-0 items-center gap-2 pl-1 text-white/45 sm:flex">
            <span className="text-[16px]">−</span>
            <span className="size-2.5 rounded-[2px] border border-white/45" />
            <span className="text-[16px]">×</span>
          </div>
        </header>

        <div className="flex min-h-0 flex-1">
          <aside className="hidden w-[16%] min-w-[170px] max-w-[250px] shrink-0 flex-col border-r border-white/[0.08] bg-[#18181c] sm:flex">
            <nav aria-label="Komet navigation" className="space-y-0.5 px-2 py-2">
              {navigation.map(({ label, Icon }) => (
                <div
                  key={label}
                  className="flex h-9 items-center gap-2.5 rounded-md px-2.5 text-[12px] text-white/75"
                >
                  <Icon size={15} className="text-white/45" />
                  {label}
                </div>
              ))}
              <div className="flex h-9 items-center justify-between px-2.5 text-[12px] text-white/70">
                <span className="flex items-center gap-2.5">
                  <Folder size={15} className="text-white/45" />
                  Project
                </span>
                <ChevronDown size={13} className="text-white/35" />
              </div>
            </nav>

            <div className="flex h-9 shrink-0 items-center justify-between border-y border-white/[0.06] px-3 text-[12px] text-white/75">
              <span className="flex items-center gap-2">
                <Folder size={14} className="text-white/45" />
                komet
              </span>
              <ChevronDown size={13} className="text-white/35" />
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto px-1.5 py-2">
              <div className="mb-1 px-2 text-[10px] text-white/35">
                komet @ fedora
              </div>
              {sessions.map((item) => (
                <button
                  key={item.id}
                  type="button"
                  aria-pressed={item.id === session.id}
                  onClick={() => setSelectedId(item.id)}
                  className={`mb-1 w-full rounded-md px-2.5 py-2 text-left transition-colors ${
                    item.id === session.id
                      ? "bg-white/[0.09] text-white"
                      : "text-white/65 hover:bg-white/[0.05] hover:text-white/85"
                  }`}
                >
                  <span className="block truncate text-[12px] leading-[1.5]">
                    {item.title}
                  </span>
                  <span className="mt-1 flex items-center gap-1.5 text-[10px] text-white/40">
                    <Circle
                      size={7}
                      fill={item.id === session.id ? "#a3e635" : "none"}
                      className={
                        item.id === session.id
                          ? "text-lime-300"
                          : "text-white/25"
                      }
                    />
                    {item.id === "greeting" ? "Working" : item.agent}
                  </span>
                </button>
              ))}

              <div className="mt-2 flex h-9 items-center justify-between px-2.5 text-[12px] text-white/60">
                <span className="flex items-center gap-2">
                  <Folder size={14} className="text-white/35" />
                  Suggu-app
                </span>
                <ArrowRight size={12} className="text-white/30" />
              </div>
              <div className="mt-1 flex items-center justify-between px-2.5 py-2 text-[11px] text-white/40">
                <span className="flex items-center gap-2">
                  <MessageSquare size={13} />
                  Threads
                </span>
                <span>1</span>
              </div>
              <div className="px-2.5 pb-1 pt-2 text-[10px] text-white/30">
                Thread
              </div>
              <div className="rounded-md px-2.5 py-2 text-[11px] leading-relaxed text-white/60">
                Dispatching Tasks To Other Providers
              </div>
            </div>
            <div className="flex h-10 shrink-0 items-center gap-2 border-t border-white/[0.06] px-3 text-[11px] text-white/50">
              <Settings size={14} />
              Settings
            </div>
          </aside>

          <main className="flex min-w-0 flex-1 flex-col bg-[#111114]">
            <div className="flex h-10 shrink-0 items-center justify-between border-b border-white/[0.06] px-4">
              <span className="text-[11px] text-white/35">Dec 22, 10:17 AM</span>
              <div className="flex items-center gap-2">
                <button
                  type="button"
                  aria-expanded={showCheckpoints}
                  onClick={() => setShowCheckpoints((shown) => !shown)}
                  className={`rounded-md px-2.5 py-1 text-[10px] transition-colors ${
                    showCheckpoints
                      ? "bg-white/10 text-white/80"
                      : "text-white/40 hover:bg-white/[0.06] hover:text-white/70"
                  }`}
                >
                  {session.checkpoints} checkpoints
                </button>
                <span className="hidden items-center gap-1 text-[10px] text-white/35 sm:flex">
                  <GitBranch size={11} />
                  {session.branch}
                </span>
              </div>
            </div>

            <div
              aria-live="polite"
              className="min-h-0 flex-1 space-y-5 overflow-y-auto px-4 py-4 sm:px-7 sm:py-5"
            >
              <div className="flex items-center gap-3 text-[10px] text-white/40">
                <span className="h-px flex-1 bg-white/[0.09]" />
                <span className="flex items-center gap-2">
                  <span className="rounded-full border border-white/[0.08] px-2 py-1">
                    GPT-5.5
                  </span>
                  <ArrowRight size={12} />
                  <span className="rounded-full border border-white/[0.08] px-2 py-1">
                    {session.agent}
                  </span>
                </span>
                <span className="h-px flex-1 bg-white/[0.09]" />
              </div>

              <div className="flex justify-end">
                <p className="max-w-[82%] rounded-2xl border border-white/[0.1] bg-white/[0.07] px-4 py-3 text-[13px] leading-relaxed text-white/90">
                  {session.prompt}
                </p>
              </div>

              <div className="space-y-3">
                <div className="flex items-center gap-2 text-[11px] text-white/40">
                  <span className="flex size-5 items-center justify-center rounded bg-white/[0.08]">
                    <Terminal size={12} />
                  </span>
                  {session.activity}
                </div>
                <p className="max-w-[95%] text-[13px] leading-[1.7] text-white/85">
                  {session.reply}
                </p>
              </div>

              <div className="flex items-center gap-3 text-[10px] text-white/35">
                <span className="h-px flex-1 bg-white/[0.07]" />
                <span>Checkpoint saved · just now</span>
                <span className="h-px flex-1 bg-white/[0.07]" />
              </div>

              {showCheckpoints && (
                <div className="flex items-center gap-3 rounded-lg border border-white/[0.08] bg-white/[0.025] px-3 py-2.5 text-[11px] text-white/55">
                  <span className="text-white/80">
                    Checkpoint {session.checkpoints}
                  </span>
                  <span className="h-px flex-1 bg-white/10" />
                  <span>Session state saved</span>
                  <Check size={13} className="text-emerald-300/80" />
                </div>
              )}

              <div className="space-y-3">
                <div className="flex items-center gap-2 text-[11px] text-white/40">
                  <span className="flex size-5 items-center justify-center rounded bg-white/[0.08]">
                    <Terminal size={12} />
                  </span>
                  Ran 4 commands · updated local preview
                </div>
                <p className="max-w-[95%] text-[13px] leading-[1.7] text-white/85">
                  {session.followUp}
                </p>
              </div>

              {sessionFollowUps.map(({ text }, index) => (
                <div key={`${session.id}-${index}`} className="space-y-3">
                  <div className="flex justify-end">
                    <p className="max-w-[82%] rounded-2xl border border-white/[0.1] bg-white/[0.07] px-4 py-3 text-[13px] leading-relaxed text-white/90">
                      {text}
                    </p>
                  </div>
                  <div className="flex items-center gap-2 text-[11px] text-white/40">
                    <span className="flex size-5 items-center justify-center rounded bg-white/[0.08]">
                      <Terminal size={12} />
                    </span>
                    Demo response · no agent connected
                  </div>
                  <p className="text-[13px] leading-[1.7] text-white/80">
                    This is sample data. Your prompt stays in this browser and
                    no files or agent sessions are changed.
                  </p>
                </div>
              ))}
            </div>

            <form
              onSubmit={sendPrompt}
              className="mx-4 mb-3 shrink-0 rounded-xl border border-white/[0.11] bg-[#19191d] px-3 py-2.5 sm:mx-7"
            >
              <input
                aria-label="Send a prompt to the demo agent"
                value={input}
                onChange={(event) => setInput(event.target.value)}
                placeholder="Do anything..."
                className="mb-2 h-8 w-full bg-transparent px-1 text-[13px] text-white/85 outline-none placeholder:text-white/35"
              />
              <div className="flex items-center justify-between">
                <div className="flex items-center gap-3 text-[11px] text-white/55">
                  <Plus size={15} />
                  <span className="flex items-center gap-1.5">
                    <span className="text-white/70">◈</span>
                    {session.agent}
                    <ChevronDown size={11} />
                  </span>
                </div>
                <div className="flex items-center gap-3">
                  <span className="hidden items-center gap-1.5 text-[10px] text-amber-200/75 sm:flex">
                    <Circle size={10} className="text-amber-300" />
                    Full access
                    <ChevronDown size={11} />
                  </span>
                  <button
                    type="submit"
                    aria-label="Send demo prompt"
                    disabled={!input.trim()}
                    className="flex size-7 items-center justify-center rounded-full bg-white text-[#111114] transition-opacity hover:opacity-80 disabled:cursor-not-allowed disabled:opacity-30"
                  >
                    <ArrowUp size={15} />
                  </button>
                </div>
              </div>
            </form>
          </main>

          {showTerminal && (
            <aside className="hidden w-[41%] min-w-[300px] max-w-[560px] shrink-0 flex-col border-l border-white/[0.08] bg-[#111114] lg:flex">
              <div className="flex h-10 shrink-0 items-center justify-between border-b border-white/[0.08] px-3">
                <div className="flex items-center gap-2 rounded-t-md border-b border-white/60 px-2 py-2 text-[11px] text-white/85">
                  <Terminal size={13} />
                  <span>Terminal</span>
                </div>
                <div className="flex items-center gap-2 text-white/40">
                  <span className="rounded border border-white/[0.08] px-2 py-1 text-[10px]">
                    npm run dev
                  </span>
                  <Plus size={13} />
                </div>
              </div>
              <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4 font-mono text-[11px] leading-[1.75] sm:px-5 sm:text-[12px]">
                {session.terminal.map((line, index) => (
                  <div
                    key={`${session.id}-terminal-${index}`}
                    className={`break-words ${
                      line.tone === "command"
                        ? "text-sky-200/90"
                        : line.tone === "success"
                          ? "text-emerald-300/90"
                          : line.tone === "warning"
                            ? "text-amber-200/85"
                            : line.tone === "info"
                              ? "text-white/65"
                              : line.tone === "muted"
                                ? "text-white/45"
                                : "text-white/80"
                    }`}
                  >
                    {line.text || "\u00a0"}
                  </div>
                ))}
                <span className="mt-1 inline-block h-4 w-2 animate-pulse bg-white/60 align-middle" />
              </div>
            </aside>
          )}
        </div>
      </div>
    </div>
  );
}
