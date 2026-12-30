import { cookies } from "next/headers";
import type { Locale } from "./messages";

export async function getLocale(): Promise<Locale> {
  return (await cookies()).get("komet-language")?.value === "fr" ? "fr" : "en";
}
