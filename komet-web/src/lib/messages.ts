export type Locale = "en" | "fr";

const en = {
  Agents: "Agents",
  Download: "Download",
  FAQ: "FAQ",
  Language: "Language",
  English: "English",
  French: "Français",
  "Download komet": "Download komet",
  "All download options": "All download options",
  "Local-first · Rust + gpui": "Local-first · Rust + gpui",
  "One control room for all your coding agents.":
    "One control room for all your coding agents.",
  "Komet drives the agent CLIs": "Komet drives the agent CLIs",
  "you already use — sessions, transcripts, tool activity and checkpoints, in a single graphite native window, entirely on your machine.":
    "you already use — sessions, transcripts, tool activity and checkpoints, in a single graphite native window, entirely on your machine.",
  "Why native": "Why native",
  "A clearer home for all your agent work":
    "A clearer home for all your agent work",
  Installation: "Installation",
  "One command per platform.": "One command per platform.",
  Questions: "Questions",
  "Your language": "Your language",
  "Fork of Zeron ↗": "Fork of Zeron ↗",
  "Is Komet yet another Electron client?": "Is Komet yet another Electron client?",
  "No. The interface runs on gpui — the GPU-accelerated framework behind Zed — and the engine is a pure Rust daemon that works both headed (window) and headless on a server.": "No. The interface runs on gpui — the GPU-accelerated framework behind Zed — and the engine is a pure Rust daemon that works both headed (window) and headless on a server.",
  "Do I need new API keys?": "Do I need new API keys?",
  "No. Komet drives the agent CLIs you already have installed and connected — it doesn't replace your access, it orchestrates it.": "No. Komet drives the agent CLIs you already have installed and connected — it doesn't replace your access, it orchestrates it.",
  "Where does my data live?": "Where does my data live?",
  "On your machine. Every device runs a small engine that stores its sessions locally. A fresh install starts in local-only mode, with no account and no network connection.": "On your machine. Every device runs a small engine that stores its sessions locally. A fresh install starts in local-only mode, with no account and no network connection.",
  "What about multi-device sync?": "What about multi-device sync?",
  "Shipped and off by default. Komet syncs through Loro CRDT across your own server (a VPS running the self-hosted sync server is enough) — you opt in explicitly with komet sync-init, never automatically.": "Shipped and off by default. Komet syncs through Loro CRDT across your own server (a VPS running the self-hosted sync server is enough) — you opt in explicitly with komet sync-init, never automatically.",
  "Automatic install script, tarball, AppImage, .deb or .rpm package.": "Automatic install script, tarball, AppImage, .deb or .rpm package.",
  "Disk image (.dmg, Apple Silicon) or launchd service via the CLI.": "Disk image (.dmg, Apple Silicon) or launchd service via the CLI.",
  "Standalone executable (.exe) or ready-to-use .zip archive.": "Standalone executable (.exe) or ready-to-use .zip archive.",
  "All binaries (.tar.gz, .AppImage, .deb, .rpm, .dmg, .exe) are on": "All binaries (.tar.gz, .AppImage, .deb, .rpm, .dmg, .exe) are on",
  Engine: "Engine",
  "Multi-agent": "Multi-agent",
  History: "History",
  Keyboard: "Keyboard",
  "Local-first": "Local-first",
  "Sync (optional)": "Sync (optional)",
  "Rust + gpui, a single binary": "Rust + gpui, a single binary",
  "Every agent, one timeline": "Every agent, one timeline",
  "Rewind that keeps its promise": "Rewind that keeps its promise",
  "Built to never leave the keyboard": "Built to never leave the keyboard",
  "Local by architecture, not by option": "Local by architecture, not by option",
  "Multi-device when you decide": "Multi-device when you decide",
  "komet — one control room for all your coding agents": "komet — one control room for all your coding agents",
  "Komet drives the agent CLIs you already use in a single native window on your machine.": "Komet drives the agent CLIs you already use in a single native window on your machine.",
  "One Rust + gpui binary starts fast and stays smooth through long session histories.": "One Rust + gpui binary starts fast and stays smooth through long session histories.",
  "Thirteen supported CLIs, one session model. Switch agents without losing the transcript, project or checkpoints.": "Thirteen supported CLIs, one session model. Switch agents without losing the transcript, project or checkpoints.",
  "Every prompt marks a worktree checkpoint. Rewind code and conversation together.": "Every prompt marks a worktree checkpoint. Rewind code and conversation together.",
  "Start, queue, steer and stop runs without leaving the keyboard.": "Start, queue, steer and stop runs without leaving the keyboard.",
  "Projects, sessions, transcripts and credentials stay on disk. No account or cloud required.": "Projects, sessions, transcripts and credentials stay on disk. No account or cloud required.",
  "Enable your own server when you need other devices. Sync stays off by default.": "Enable your own server when you need other devices. Sync stays off by default.",
} as const;

const fr: Record<keyof typeof en, string> = {
  Agents: "Agents",
  Download: "Télécharger",
  FAQ: "FAQ",
  Language: "Langue",
  English: "Anglais",
  French: "Français",
  "Download komet": "Télécharger komet",
  "All download options": "Toutes les options de téléchargement",
  "Local-first · Rust + gpui": "Local · Rust + gpui",
  "One control room for all your coding agents.":
    "Un seul espace pour tous vos agents de programmation.",
  "Komet drives the agent CLIs": "Komet pilote les interfaces en ligne de commande",
  "you already use — sessions, transcripts, tool activity and checkpoints, in a single graphite native window, entirely on your machine.":
    "que vous utilisez déjà : sessions, conversations, activité des outils et points de sauvegarde, dans une fenêtre native, entièrement sur votre machine.",
  "Why native": "Pourquoi une application native",
  "A clearer home for all your agent work":
    "Un espace plus clair pour tout votre travail avec les agents",
  Installation: "Installation",
  "One command per platform.": "Une commande pour chaque plateforme.",
  Questions: "Questions fréquentes",
  "Your language": "Votre langue",
  "Fork of Zeron ↗": "Fork de Zeron ↗",
  "Is Komet yet another Electron client?": "Komet est-il encore une application Electron ?",
  "No. The interface runs on gpui — the GPU-accelerated framework behind Zed — and the engine is a pure Rust daemon that works both headed (window) and headless on a server.": "Non. L’interface utilise gpui, le framework accéléré par GPU de Zed. Le moteur est un service Rust qui fonctionne avec fenêtre ou en mode headless sur un serveur.",
  "Do I need new API keys?": "Me faut-il de nouvelles clés API ?",
  "No. Komet drives the agent CLIs you already have installed and connected — it doesn't replace your access, it orchestrates it.": "Non. Komet pilote les interfaces en ligne de commande des agents déjà installés et connectés. Il orchestre vos accès sans les remplacer.",
  "Where does my data live?": "Où sont stockées mes données ?",
  "On your machine. Every device runs a small engine that stores its sessions locally. A fresh install starts in local-only mode, with no account and no network connection.": "Sur votre machine. Chaque appareil exécute un petit moteur qui conserve les sessions localement. Une nouvelle installation démarre sans compte ni connexion réseau.",
  "What about multi-device sync?": "Et la synchronisation entre appareils ?",
  "Shipped and off by default. Komet syncs through Loro CRDT across your own server (a VPS running the self-hosted sync server is enough) — you opt in explicitly with komet sync-init, never automatically.": "Elle est intégrée et désactivée par défaut. Komet synchronise les appareils via Loro CRDT et votre propre serveur (un VPS suffit). Activez-la explicitement avec komet sync-init.",
  "Automatic install script, tarball, AppImage, .deb or .rpm package.": "Script d’installation automatique, archive tar.gz, AppImage, paquet .deb ou .rpm.",
  "Disk image (.dmg, Apple Silicon) or launchd service via the CLI.": "Image disque (.dmg, Apple Silicon) ou service launchd via la CLI.",
  "Standalone executable (.exe) or ready-to-use .zip archive.": "Exécutable autonome (.exe) ou archive .zip prête à l’emploi.",
  "All binaries (.tar.gz, .AppImage, .deb, .rpm, .dmg, .exe) are on": "Tous les binaires (.tar.gz, .AppImage, .deb, .rpm, .dmg, .exe) sont sur",
  Engine: "Moteur",
  "Multi-agent": "Multi-agent",
  History: "Historique",
  Keyboard: "Clavier",
  "Local-first": "Local",
  "Sync (optional)": "Synchronisation (facultative)",
  "Rust + gpui, a single binary": "Rust + gpui, un seul binaire",
  "Every agent, one timeline": "Tous les agents, une seule chronologie",
  "Rewind that keeps its promise": "Revenir en arrière en toute confiance",
  "Built to never leave the keyboard": "Conçu pour tout faire au clavier",
  "Local by architecture, not by option": "Local par conception, pas par option",
  "Multi-device when you decide": "Plusieurs appareils, quand vous le souhaitez",
  "komet — one control room for all your coding agents": "komet — un espace unique pour vos agents de programmation",
  "Komet drives the agent CLIs you already use in a single native window on your machine.": "Komet pilote les agents en ligne de commande que vous utilisez déjà, dans une fenêtre native sur votre machine.",
  "One Rust + gpui binary starts fast and stays smooth through long session histories.": "Un binaire Rust + gpui démarre vite et reste fluide même avec un long historique de sessions.",
  "Thirteen supported CLIs, one session model. Switch agents without losing the transcript, project or checkpoints.": "Treize interfaces en ligne de commande prises en charge, un modèle de session. Changez d’agent sans perdre la conversation, le projet ni les points de sauvegarde.",
  "Every prompt marks a worktree checkpoint. Rewind code and conversation together.": "Chaque demande crée un point de sauvegarde du worktree. Revenez ensemble sur le code et la conversation.",
  "Start, queue, steer and stop runs without leaving the keyboard.": "Démarrez, mettez en attente, pilotez et arrêtez les exécutions au clavier.",
  "Projects, sessions, transcripts and credentials stay on disk. No account or cloud required.": "Les projets, sessions, conversations et identifiants restent sur le disque. Aucun compte ni cloud requis.",
  "Enable your own server when you need other devices. Sync stays off by default.": "Activez votre propre serveur pour utiliser d’autres appareils. La synchronisation reste désactivée par défaut.",
};

export function t(locale: Locale, key: string): string {
  const english = en[key as keyof typeof en] ?? key;
  if (locale !== "fr") return english;
  const translated = fr[key as keyof typeof fr];
  if (!translated && process.env.NODE_ENV !== "production") {
    console.warn(`Missing French translation: ${key}`);
  }
  return translated ?? english;
}

export function browserLocale(language: string): Locale {
  return language.toLowerCase().startsWith("fr") ? "fr" : "en";
}
