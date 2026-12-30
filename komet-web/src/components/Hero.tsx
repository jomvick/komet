"use client";

import { ClaudeCode, Codex, Grok } from "@lobehub/icons";
import DownloadButton from "./DownloadButton";
import KometDemo from "./KometDemo";
import { useLatestRelease } from "@/lib/useLatestRelease";
import type { Locale } from "@/lib/messages";
import { t } from "@/lib/messages";

const agents = [
  { name: "Claude Code", Icon: ClaudeCode },
  { name: "Codex", Icon: Codex },
  { name: "Grok", Icon: Grok },
];

// The aurora photo is the backdrop; the app window sits in the normal flow
// above it, fully visible, in its own frame.
const STAGE_H = "h-[150%]";
// Shifted up so the limb lands at ~62% of the viewport instead of below the fold.
const STAGE_IMG = "h-full w-full object-cover object-bottom -translate-y-[27%]";

export default function Hero({ locale }: { locale: Locale }) {
  const release = useLatestRelease();

  return (
    <section className="relative isolate left-1/2 flex min-h-screen w-screen -translate-x-1/2 flex-col items-center px-5 pt-16 pb-16 text-center md:px-10">
      {/* backdrop photo + scrims */}
      <div
        aria-hidden
        className="pointer-events-none absolute inset-0 -z-10 overflow-hidden"
      >
        <div className={`absolute inset-x-0 top-0 ${STAGE_H}`}>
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
      <div className="inline-flex items-center gap-2 rounded-full border border-white/10 bg-white/[0.04] px-3 py-1 text-[11px] text-muted-foreground backdrop-blur-sm">
        <span className="size-1.5 rounded-full bg-emerald-400 shadow-[0_0_8px_rgba(52,211,153,0.8)]" />
        {release ? `v${release.version} is out` : t(locale, "Local-first · Rust + gpui")}
      </div>

      {/* Headline */}
      <h1 className="mt-4 max-w-2xl text-[clamp(1.9rem,3.6vw,3rem)] leading-[1.08] font-medium tracking-[-0.02em] text-balance text-foreground">
        {t(locale, "One control room for all your coding agents.")}
      </h1>

      {/* Sub */}
      <p className="mt-4 max-w-md text-[13px] leading-relaxed text-pretty text-muted-foreground">
        {t(locale, "Komet drives the agent CLIs")}{" "}
        <span className="inline-flex flex-nowrap items-center gap-1 align-middle whitespace-nowrap">
          {agents.map(({ name, Icon }) => (
            <span
              key={name}
              title={name}
              className="inline-flex text-muted-foreground/70 transition-colors hover:text-foreground"
            >
              <Icon size={13} />
            </span>
          ))}
        </span>{" "}
        {t(locale, "you already use — sessions, transcripts, tool activity and checkpoints, in a single graphite native window, entirely on your machine.")}
      </p>

      {/* CTA */}
      <div className="mt-6 flex flex-wrap items-center justify-center gap-x-4 gap-y-2">
        <DownloadButton label={t(locale, "Download komet")} pill />
        <span className="font-mono text-[12px] text-foreground/70">
          {release ? `v${release.version}` : ""}
        </span>
      </div>

      <p className="mt-3 text-[12px]">
        <a
          href="https://github.com/jomvick/komet/releases/latest"
          target="_blank"
          rel="noreferrer"
          className="text-foreground/80 underline decoration-foreground/40 underline-offset-4 transition-colors hover:text-foreground hover:decoration-foreground"
        >
          {t(locale, "All download options")}
        </a>
      </p>

      {/* Interactive app demo — all activity and data are simulated locally */}
      <div className="relative mt-10 w-full max-w-7xl">
        <div
          aria-hidden
          className="absolute -inset-x-10 -top-8 bottom-0 rounded-[2.5rem] bg-[radial-gradient(60%_55%_at_50%_0%,rgba(80,150,255,0.28),transparent_70%)] blur-2xl"
        />
        <div className="relative overflow-hidden rounded-xl border border-white/15 bg-charcoal/70 shadow-[0_30px_90px_-20px_rgba(0,0,0,0.9),0_0_0_1px_rgba(255,255,255,0.04)_inset]">
          <KometDemo />
        </div>
      </div>
    </section>
  );
}
