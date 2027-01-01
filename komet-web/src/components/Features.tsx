import {
  ArrowRight,
  Check,
  ChevronRight,
  Circle,
  Command,
  Database,
  HardDrive,
  LockKeyhole,
  Server,
  Terminal,
} from "lucide-react";
import { allAgents } from "@/lib/agents";
import { features } from "@/lib/data";
import type { Locale } from "@/lib/messages";
import { t } from "@/lib/messages";

type Feature = (typeof features)[number];

const summaries: Record<Feature["tag"], string> = {
  Engine:
    "One Rust + gpui binary starts fast and stays smooth through long session histories.",
  "Multi-agent":
    "Thirteen supported CLIs, one session model. Switch agents without losing the transcript, project or checkpoints.",
  History:
    "Every prompt marks a worktree checkpoint. Rewind code and conversation together.",
  Keyboard:
    "Start, queue, steer and stop runs without leaving the keyboard.",
  "Local-first":
    "Projects, sessions, transcripts and credentials stay on disk. No account or cloud required.",
  "Sync (optional)":
    "Enable your own server when you need other devices. Sync stays off by default.",
};

function CardCopy({ feature, locale }: { feature: Feature; locale: Locale }) {
  return (
    <div className="px-6 pb-7 pt-5 md:px-8 md:pb-8">
      <p className="font-mono text-[10px] tracking-[0.14em] text-muted-foreground/60 uppercase">
        {t(locale, feature.tag)}
      </p>
      <h3 className="mt-2 text-[18px] font-medium tracking-tight text-foreground md:text-[20px]">
        {t(locale, feature.title)}
      </h3>
      <p className="mt-2 max-w-2xl text-[13px] leading-relaxed text-muted-foreground md:text-sm">
        {t(locale, summaries[feature.tag])}
      </p>
    </div>
  );
}

function FeatureCard({
  feature,
  locale,
  className,
  visual,
}: {
  feature: Feature;
  locale: Locale;
  className: string;
  visual: React.ReactNode;
}) {
  return (
    <article
      className={`flex min-h-[300px] flex-col overflow-hidden rounded-[24px] border border-white/[0.09] bg-[#151518] ${className}`}
    >
      {visual}
      <CardCopy feature={feature} locale={locale} />
    </article>
  );
}

export default function Features({ locale }: { locale: Locale }) {
  const [engine, agents, history, keyboard, local, sync] = features;

  return (
    <section id="features" className="relative left-1/2 w-screen -translate-x-1/2 scroll-mt-16 px-5 py-20 md:px-10 md:py-28">
      <div className="mx-auto max-w-[1280px]">
        <div className="mb-9 max-w-2xl">
          <div className="font-mono text-[11px] tracking-[0.14em] text-muted-foreground/80 uppercase">
            {t(locale, "Why native")}
          </div>
          <h2 className="mt-3 text-[30px] leading-tight font-medium tracking-tight text-foreground md:text-[36px]">
            {t(locale, "A clearer home for all your agent work")}
          </h2>
        </div>

        <div className="grid gap-4 md:grid-cols-2 lg:grid-cols-12">
          <FeatureCard
            feature={agents}
            locale={locale}
            className="min-h-[560px] md:col-span-2 lg:col-span-7 lg:row-span-2"
            visual={
              <div className="relative flex min-h-[320px] flex-1 items-center overflow-hidden bg-[radial-gradient(70%_85%_at_50%_0%,rgba(108,125,255,0.12),transparent_72%)] px-5 py-8 md:min-h-[380px] md:px-10">
                <div className="feature-glass backdrop-blur-xl backdrop-saturate-150 mx-auto w-full max-w-[700px] overflow-hidden rounded-2xl">
                  <div className="flex items-center justify-between border-b border-white/[0.07] px-4 py-3">
                    <span className="text-[12px] text-white/75">
                      # auth-refactor
                    </span>
                    <span className="flex -space-x-1.5">
                      {allAgents
                        .filter(({ name }) =>
                          ["Claude Code", "Codex", "Grok"].includes(name),
                        )
                        .map(({ name, Icon }) => (
                        <span
                          key={name}
                          title={name}
                          className="flex size-7 items-center justify-center rounded-full border border-[#1a1a1d] bg-[#29292f] text-white/75"
                        >
                          {Icon ? (
                            <Icon size={14} />
                          ) : (
                            <span className="font-mono text-[10px]">M</span>
                          )}
                        </span>
                      ))}
                    </span>
                  </div>
                  <div className="space-y-4 p-5 md:p-6">
                    <div className="flex gap-3">
                      <span className="flex size-8 shrink-0 items-center justify-center rounded-full bg-indigo-400/15 font-mono text-[11px] text-indigo-200">
                        CC
                      </span>
                      <div>
                        <p className="text-[12px] font-medium text-white/85">
                          Claude Code{" "}
                          <span className="ml-1 font-normal text-white/35">
                            9:12
                          </span>
                        </p>
                        <p className="mt-1 text-[13px] leading-relaxed text-white/70">
                          I found the refresh-token edge case. I&apos;ll patch
                          the session store and add a regression test.
                        </p>
                      </div>
                    </div>
                    <div className="flex items-center gap-3 text-[10px] text-white/35">
                      <span className="h-px flex-1 bg-white/[0.08]" />
                      Agent switched · same session and worktree
                      <span className="h-px flex-1 bg-white/[0.08]" />
                    </div>
                    <div className="flex gap-3">
                      <span className="flex size-8 shrink-0 items-center justify-center rounded-full bg-emerald-400/15 font-mono text-[11px] text-emerald-200">
                        CX
                      </span>
                      <div>
                        <p className="text-[12px] font-medium text-white/85">
                          Codex{" "}
                          <span className="ml-1 font-normal text-white/35">
                            9:18
                          </span>
                        </p>
                        <p className="mt-1 text-[13px] leading-relaxed text-white/70">
                          The patch is ready. 8 tests pass; the checkpoint is
                          saved on this project.
                        </p>
                      </div>
                    </div>
                    <div className="flex gap-3">
                      <span className="flex size-8 shrink-0 items-center justify-center rounded-full bg-amber-400/15 font-mono text-[11px] text-amber-100">
                        GK
                      </span>
                      <div>
                        <p className="text-[12px] font-medium text-white/85">
                          Grok{" "}
                          <span className="ml-1 font-normal text-white/35">
                            9:21
                          </span>
                        </p>
                        <p className="mt-1 text-[13px] leading-relaxed text-white/70">
                          Reviewed the diff. No regressions found.
                        </p>
                      </div>
                    </div>
                  </div>
                  <div className="flex items-center gap-2 border-t border-white/[0.07] px-4 py-3 text-[10px] text-white/40">
                    <Circle size={7} className="fill-emerald-300 text-emerald-300" />
                    Shared transcript
                    <span className="ml-auto">3 agents · 1 worktree</span>
                  </div>
                  <div className="m-3 flex items-center justify-between rounded-lg border border-white/[0.08] bg-[#141417] px-3 py-2.5 text-[10px] text-white/35">
                    <span>Do anything...</span>
                    <span className="flex items-center gap-2 text-white/50">
                      Auto
                      <ArrowRight size={11} />
                    </span>
                  </div>
                </div>
              </div>
            }
          />

          <FeatureCard
            feature={engine}
            locale={locale}
            className="lg:col-span-5"
            visual={
              <div className="feature-glass backdrop-blur-xl backdrop-saturate-150 mx-5 my-5 flex flex-1 flex-col justify-center gap-4 rounded-2xl px-5 py-5 md:mx-8 md:px-6">
                <div className="flex items-center gap-2 text-[11px] text-white/45">
                  <Terminal size={14} />
                  <span className="font-mono">komet --version</span>
                  <ArrowRight size={12} />
                  <span className="font-mono text-white/70">v1.3.11</span>
                </div>
                <div className="flex items-end gap-3">
                  <span className="text-[42px] leading-none font-medium tracking-tight text-white md:text-[50px]">
                    1
                  </span>
                  <span className="pb-1 text-[13px] text-white/55">
                    native binary
                  </span>
                </div>
                <div className="flex gap-2">
                  <span className="rounded-full border border-white/10 px-2.5 py-1 font-mono text-[10px] text-white/50">
                    Rust
                  </span>
                  <span className="rounded-full border border-white/10 px-2.5 py-1 font-mono text-[10px] text-white/50">
                    gpui
                  </span>
                </div>
              </div>
            }
          />

          <FeatureCard
            feature={local}
            locale={locale}
            className="lg:col-span-5"
            visual={
              <div className="flex flex-1 items-center px-6 pt-6 md:px-8">
                <div className="feature-glass backdrop-blur-xl backdrop-saturate-150 w-full overflow-hidden rounded-xl">
                  <div className="flex items-center justify-between border-b border-white/[0.07] px-3 py-2.5 text-[11px]">
                    <span className="text-white/75">On this computer</span>
                    <LockKeyhole size={13} className="text-white/40" />
                  </div>
                  {[
                    ["Workspace", "project files"],
                    ["Sessions", "transcripts + checkpoints"],
                    ["Credentials", "local store"],
                  ].map(([label, detail]) => (
                    <div
                      key={label}
                      className="flex items-center gap-2.5 border-b border-white/[0.05] px-3 py-2 last:border-0"
                    >
                      <Database size={13} className="text-white/40" />
                      <span className="text-[11px] text-white/75">{label}</span>
                      <span className="ml-auto truncate text-[10px] text-white/35">
                        {detail}
                      </span>
                    </div>
                  ))}
                </div>
              </div>
            }
          />

          <FeatureCard
            feature={history}
            locale={locale}
            className="lg:col-span-4"
            visual={
              <div className="feature-glass backdrop-blur-xl backdrop-saturate-150 mx-5 my-5 flex flex-1 flex-col justify-center rounded-2xl px-5 py-4 md:mx-6 md:px-6">
                <div className="flex items-center justify-between text-[11px] text-white/55">
                  <span className="flex items-center gap-2">
                    <HardDrive size={14} />
                    Worktree history
                  </span>
                  <span className="font-mono text-[10px]">4 checkpoints</span>
                </div>
                <div className="relative mt-8 flex items-center justify-between">
                  <span className="absolute inset-x-1 top-1/2 h-px -translate-y-1/2 bg-white/10" />
                  {[1, 2, 3, 4].map((step) => (
                    <span
                      key={step}
                      className={`relative flex size-3.5 items-center justify-center rounded-full border ${
                        step === 4
                          ? "border-white bg-white shadow-[0_0_16px_rgba(255,255,255,0.35)]"
                          : "border-white/30 bg-[#151518]"
                      }`}
                    >
                      {step < 4 && (
                        <span className="size-1 rounded-full bg-white/40" />
                      )}
                    </span>
                  ))}
                </div>
                <div className="mt-3 flex justify-between font-mono text-[9px] text-white/35">
                  <span>prompt</span>
                  <span>tool call</span>
                  <span>edit</span>
                  <span>now</span>
                </div>
                <div className="mt-5 flex items-center gap-2 text-[11px] text-white/55">
                  <Check size={13} className="text-emerald-300/80" />
                  Code and conversation move together
                </div>
              </div>
            }
          />

          <FeatureCard
            feature={keyboard}
            locale={locale}
            className="lg:col-span-4"
            visual={
              <div className="flex flex-1 flex-col justify-center px-6 pt-6 md:px-8">
                <div className="grid grid-cols-3 gap-2">
                  {[
                    ["⌘ N", "New session"],
                    ["↵", "Queue next"],
                    ["Esc", "Stop run"],
                  ].map(([key, label]) => (
                    <div key={label} className="text-center">
                      <kbd className="feature-glass backdrop-blur-xl backdrop-saturate-150 flex h-11 items-center justify-center rounded-lg font-mono text-[13px] text-white/80">
                        {key}
                      </kbd>
                      <span className="mt-2 block text-[10px] text-white/40">
                        {label}
                      </span>
                    </div>
                  ))}
                </div>
                <div className="mt-5 flex items-center gap-2 text-[11px] text-white/45">
                  <Command size={13} />
                  Keep your hands on the keyboard
                </div>
              </div>
            }
          />

          <FeatureCard
            feature={sync}
            locale={locale}
            className="lg:col-span-4"
            visual={
              <div className="flex flex-1 flex-col justify-center px-6 pt-6 md:px-8">
                <div className="flex items-center gap-3">
                  <div className="feature-glass backdrop-blur-xl backdrop-saturate-150 flex flex-1 items-center gap-2 rounded-lg px-3 py-3">
                    <HardDrive size={15} className="text-white/50" />
                    <span className="text-[11px] text-white/70">This device</span>
                  </div>
                  <ArrowRight size={14} className="shrink-0 text-white/30" />
                  <div className="feature-glass backdrop-blur-xl backdrop-saturate-150 flex flex-1 items-center gap-2 rounded-lg px-3 py-3">
                    <Server size={15} className="text-white/50" />
                    <span className="text-[11px] text-white/70">Your server</span>
                  </div>
                </div>
                <div className="mt-4 flex items-center gap-2 text-[10px] text-white/40">
                  <span className="rounded-full border border-white/10 px-2 py-1 font-mono">
                    OFF BY DEFAULT
                  </span>
                  <ChevronRight size={12} />
                  <span>Opt in when you need it</span>
                </div>
              </div>
            }
          />
        </div>
      </div>
    </section>
  );
}

