import type { Metadata, Viewport } from "next";
import { GeistSans } from "geist/font/sans";
import { GeistMono } from "geist/font/mono";
import { SITE_URL } from "@/lib/site";
import { getLocale } from "@/lib/i18n";
import { t } from "@/lib/messages";
import "./globals.css";

export async function generateMetadata(): Promise<Metadata> {
  const locale = await getLocale();
  const title = t(locale, "komet — one control room for all your coding agents");
  const description = t(
    locale,
    "Komet drives the agent CLIs you already use in a single native window on your machine.",
  );
  return {
    metadataBase: new URL(SITE_URL),
    title,
    description,
    openGraph: {
      title,
      description,
      url: SITE_URL,
      siteName: "komet",
      type: "website",
      locale: locale === "fr" ? "fr_FR" : "en_US",
    },
    twitter: { card: "summary_large_image", title, description },
  };
}

export const viewport: Viewport = {
  themeColor: "#1e1e1e",
};

export default async function RootLayout({ children }: LayoutProps<"/">) {
  const locale = await getLocale();
  return (
    <html
      lang={locale}
      className={`${GeistSans.variable} ${GeistMono.variable} min-h-dvh antialiased`}
    >
      <body className="bg-background text-foreground">
        <div className="mx-auto w-full max-w-[1100px]">
          {children}
        </div>
      </body>
    </html>
  );
}
