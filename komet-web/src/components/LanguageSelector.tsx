"use client";

import { useEffect } from "react";
import { useRouter } from "next/navigation";
import type { Locale } from "@/lib/messages";
import { browserLocale, t } from "@/lib/messages";

export default function LanguageSelector({ locale }: { locale: Locale }) {
  const router = useRouter();

  useEffect(() => {
    if (document.cookie.split("; ").some((cookie) => cookie.startsWith("komet-language="))) return;
    const preferred = browserLocale(navigator.languages?.[0] ?? navigator.language);
    const secure = window.location.protocol === "https:" ? "; Secure" : "";
    document.cookie = `komet-language=${preferred}; Path=/; Max-Age=31536000; SameSite=Lax${secure}`;
    if (preferred !== locale) router.refresh();
  }, [locale, router]);

  function selectLanguage(next: Locale) {
    const secure = window.location.protocol === "https:" ? "; Secure" : "";
    document.cookie = `komet-language=${next}; Path=/; Max-Age=31536000; SameSite=Lax${secure}`;
    router.refresh();
  }

  return (
    <label className="inline-flex items-center">
      <span className="sr-only">{t(locale, "Your language")}</span>
      <select
        aria-label={t(locale, "Your language")}
        value={locale}
        onChange={(event) => selectLanguage(event.target.value as Locale)}
        className="cursor-pointer rounded-md border border-white/15 bg-black/25 px-2.5 py-1 text-xs text-white/80 backdrop-blur-sm transition-colors hover:border-white/30 hover:text-white"
      >
        <option value="en">{t(locale, "English")}</option>
        <option value="fr">{t(locale, "French")}</option>
      </select>
    </label>
  );
}
