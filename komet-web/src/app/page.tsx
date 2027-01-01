import Nav from "@/components/Nav";
import Hero from "@/components/Hero";
import Features from "@/components/Features";
import AgentsOrbit from "@/components/AgentsOrbit";
import AgentSwitch from "@/components/AgentSwitch";
import MemoryHandoff from "@/components/MemoryHandoff";
import UsageTable from "@/components/UsageTable";
import Topology from "@/components/Topology";
import Downloads from "@/components/Downloads";
import Vps from "@/components/Vps";
import Faq from "@/components/Faq";
import Changelog from "@/components/Changelog";
import Footer from "@/components/Footer";
import { getLocale } from "@/lib/i18n";
import { t } from "@/lib/messages";

const highlights = [
  ["One timeline", "Thirteen supported CLIs, one session model. Switch agents without losing the transcript, project or checkpoints."],
  ["Rewind together", "Every prompt marks a worktree checkpoint. Rewind code and conversation together."],
  ["Local by default", "Projects, sessions, transcripts and credentials stay on disk. No account or cloud required."],
];

export default async function Home() {
  const locale = await getLocale();
  return (
    <>
      <Nav locale={locale} />
      <main>
        <Hero locale={locale} />
        <section aria-label={t(locale, "Komet at a glance")} className="relative left-1/2 w-screen -translate-x-1/2 border-y border-white/[0.09] bg-[#0d0f12]">
          <div className="mx-auto grid max-w-[1280px] divide-y divide-white/[0.09] px-5 md:grid-cols-3 md:divide-x md:divide-y-0 md:px-10">
            {highlights.map(([title, copy]) => (
              <div key={title} className="px-0 py-5 md:px-7 md:py-6 first:md:pl-0 last:md:pr-0">
                <h2 className="text-sm font-medium text-white">{t(locale, title)}</h2>
                <p className="mt-1.5 text-[13px] leading-relaxed text-white/60">{t(locale, copy)}</p>
              </div>
            ))}
          </div>
        </section>
        <Features locale={locale} />
        <AgentsOrbit />
        <AgentSwitch />
        <MemoryHandoff />
        <UsageTable />
        <Topology />
        <Downloads locale={locale} />
        <Vps />
        <Faq locale={locale} />
        <Changelog />
      </main>
      <Footer locale={locale} />
    </>
  );
}
