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

export default async function Home() {
  const locale = await getLocale();
  return (
    <>
      <Nav locale={locale} />
      <main>
        <Hero locale={locale} />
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
