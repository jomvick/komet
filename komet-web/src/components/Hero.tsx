"use client";

import { ClaudeCode, Codex, Grok } from "@lobehub/icons";
import DownloadButton from "./DownloadButton";
import { useLatestRelease } from "@/lib/useLatestRelease";
import type { Locale } from "@/lib/messages";
import { t } from "@/lib/messages";

const agents = [
  { name: "Claude Code", Icon: ClaudeCode },
  { name: "Codex", Icon: Codex },
  { name: "Grok", Icon: Grok },
];

const STAGE_H = "h-full";
const STAGE_IMG = "h-full w-full object-cover object-[center_42%]";

export default function Hero({ locale }: { locale: Locale }) {
  const release = useLatestRelease();

  return (
    <section className="relative isolate left-1/2 flex min-h-[620px] w-screen -translate-x-1/2 flex-col items-center justify-center overflow-hidden px-5 pb-16 pt-24 text-center md:min-h-[650px] md:px-10 md:pb-20">
      {/* backdrop photo + scrims */}
      <div
        aria-hidden
        className="pointer-events-none absolute inset-0 -z-10 overflow-hidden"
      >
        <div className={`absolute inset-0 ${STAGE_H}`}>
          <img src="/aurora-earth.jpg" alt="" className={STAGE_IMG} />
        </div>

        {/* darken the top for the nav and the copy, leave the planet alone */}
        <div className="absolute inset-0 bg-[linear-gradient(to_bottom,rgba(4,7,13,0.78)_0%,rgba(4,7,13,0.5)_28%,rgba(4,7,13,0.18)_52%,transparent_100%)]" />

        {/* soft glow behind the headline */}
        <div className="absolute inset-x-0 top-0 h-[46%] bg-[radial-gradient(55%_60%_at_50%_28%,rgba(90,160,255,0.12)_0%,transparent_70%)]" />

        {/* fade the planet into the page below */}
        <div className="absolute inset-x-0 bottom-0 h-[18vh] bg-gradient-to-b from-transparent via-background/85 to-background" />
      </div>

      {/* Badge */}
      <div className="inline-flex items-center gap-2 rounded-sm border border-white/10 bg-white/[0.07] px-2.5 py-1 text-[11px] text-white/80 backdrop-blur-sm">
        <span className="size-1.5 rounded-full bg-emerald-400 shadow-[0_0_8px_rgba(52,211,153,0.8)]" />
        {release ? `v${release.version} is out` : t(locale, "Local-first · Rust + gpui")}
      </div>

      {/* Headline */}
      <h1 className="mt-5 max-w-4xl text-[clamp(2.35rem,5vw,4rem)] leading-[1.02] font-semibold tracking-[-0.045em] text-balance text-white">
        {t(locale, "One control room for all your coding agents.")}
      </h1>

      {/* Sub */}
      <p className="mt-5 max-w-2xl text-[14px] leading-relaxed text-pretty text-white/75 md:text-base">
        {t(locale, "Komet drives the agent CLIs")}{" "}
        <span className="inline-flex flex-nowrap items-center gap-1 align-middle whitespace-nowrap">
          {agents.map(({ name, Icon }) => (
            <span
              key={name}
              title={name}
              className="inline-flex text-white/80 transition-colors hover:text-white"
            >
              <Icon size={13} />
            </span>
          ))}
        </span>{" "}
        {t(locale, "you already use — sessions, transcripts, tool activity and checkpoints, in a single graphite native window, entirely on your machine.")}
      </p>

      {/* CTA */}
      <div className="mt-6 flex flex-wrap items-center justify-center gap-x-4 gap-y-2">
        <DownloadButton label={t(locale, "Download komet")} variant="accent" />
        <a href="#features" className="inline-flex h-10 items-center gap-2 rounded-md border border-white/25 bg-white/[0.06] px-4 text-sm font-medium text-white transition-colors hover:bg-white/[0.12]">
          {t(locale, "Explore features")}
        </a>
      </div>

      <p className="mt-3 text-[12px]">
        <span className="text-white/70">{release ? `v${release.version} · ` : ""}{t(locale, "No account. Runs locally.")}</span>
      </p>

      <div className="mt-9 flex flex-wrap items-center justify-center gap-x-5 gap-y-2 text-[12px] text-white/60">
        <span>{t(locale, "Works with the agents you already use")}</span>
        <span aria-hidden className="hidden h-3 w-px bg-white/25 sm:block" />
        <span className="flex items-center gap-3 text-white/80">
          {agents.map(({ name, Icon }) => <span key={name} title={name}><Icon size={17} /></span>)}
          <span className="text-white/45">+ more</span>
        </span>
      </div>
    </section>
  );
}
