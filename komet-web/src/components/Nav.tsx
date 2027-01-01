import Link from "next/link";
import type { Locale } from "@/lib/messages";
import { t } from "@/lib/messages";
import LanguageSelector from "./LanguageSelector";

const links = [
  { href: "#features", label: "Features" },
  { href: "#agents", label: "Agents" },
  { href: "#downloads", label: "Download" },
  { href: "#faq", label: "FAQ" },
] as const;

export default function Nav({ locale }: { locale: Locale }) {
  return (
    <header className="absolute left-1/2 top-0 z-20 w-screen -translate-x-1/2">
      <div className="mx-auto flex h-16 w-full max-w-[1280px] items-center justify-between px-5 md:px-10">
        {/* Logo */}
        <Link href="/" className="flex items-center gap-2.5 text-white">
          <img
            src="/komet.png"
            alt=""
            className="size-7 rounded-[6px] object-contain"
          />
          <span className="text-[15px] font-semibold tracking-tight">komet</span>
        </Link>

        {/* Center links */}
        <nav className="hidden items-center gap-7 md:flex">
          {links.map((l) => (
            <a
              key={l.href}
              href={l.href}
              className="text-[13.5px] font-medium text-white/80 transition-colors hover:text-white"
            >
              {t(locale, l.label)}
            </a>
          ))}
        </nav>

        {/* Right actions */}
        <div className="flex items-center gap-3.5">
          <LanguageSelector locale={locale} />
          <a
            href="https://github.com/jomvick/komet"
            target="_blank"
            rel="noreferrer"
            aria-label="GitHub"
            className="text-white/80 transition-colors outline-none hover:text-white"
          >
            <svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" className="size-5">
              <path
                fill="currentColor"
                d="M12 2A10 10 0 0 0 2 12c0 4.42 2.87 8.17 6.84 9.5c.5.08.66-.23.66-.5v-1.69c-2.77.6-3.36-1.34-3.36-1.34c-.46-1.16-1.11-1.47-1.11-1.47c-.91-.62.07-.6.07-.6c1 .07 1.53 1.03 1.53 1.03c.87 1.52 2.34 1.07 2.91.83c.09-.65.35-1.09.63-1.34c-2.22-.25-4.55-1.11-4.55-4.92c0-1.11.38-2 1.03-2.71c-.1-.25-.45-1.29.1-2.64c0 0 .84-.27 2.75 1.02c.79-.22 1.65-.33 2.5-.33s1.71.11 2.5.33c1.91-1.29 2.75-1.02 2.75-1.02c.55 1.35.2 2.39.1 2.64c.65.71 1.03 1.6 1.03 2.71c0 3.82-2.34 4.66-4.57 4.91c.36.31.69.92.69 1.85V21c0 .27.16.59.67.5C19.14 20.16 22 16.42 22 12A10 10 0 0 0 12 2"
              />
            </svg>
          </a>

          <a
            href="#downloads"
            className="inline-flex h-8 items-center justify-center rounded-md bg-white px-3.5 text-[13px] font-medium text-[#0b0c0e] transition-colors hover:bg-white/90"
          >
            {t(locale, "Download")}
          </a>
        </div>
      </div>
    </header>
  );
}
