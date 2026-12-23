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

export default function Home() {
  return (
    <>
      <Nav />
      <main>
        <Hero />
        <Features />
        <AgentsOrbit />
        <AgentSwitch />
        <MemoryHandoff />
        <UsageTable />
        <Topology />
        <Downloads />
        <Vps />
        <Faq />
        <Changelog />
      </main>
      <Footer />
    </>
  );
}
