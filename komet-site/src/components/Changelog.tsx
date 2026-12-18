import { releases } from "@/lib/data";

export default function Changelog() {
  return (
    <section className="px-5 py-16 md:px-10">
      <div className="flex items-baseline justify-between gap-4">
        <div className="font-mono text-[11px] tracking-[0.14em] text-muted-foreground/80 uppercase">
          Changelog
        </div>
        <a
          href="https://github.com/jomvick/komet/releases"
          target="_blank"
          rel="noreferrer"
          className="text-xs text-muted-foreground transition-colors hover:text-foreground"
        >
          All releases ↗
        </a>
      </div>

      <ol className="mt-6 w-full max-w-3xl">
        {releases.map((r) => (
          <li
            key={r.version}
            className="grid gap-2 border-t border-border py-6 first:border-t-0 first:pt-0 md:grid-cols-[7rem_1fr] md:gap-8"
          >
            <div className="flex items-baseline gap-2 md:flex-col md:items-start md:gap-0.5">
              <span className="font-mono text-sm font-medium">{r.version}</span>
              <span className="text-xs text-muted-foreground">{r.date}</span>
            </div>
            <ul className="list-disc space-y-1.5 pl-4 marker:text-muted-foreground/60">
              {r.highlights.map((h) => (
                <li
                  key={h}
                  className="text-sm leading-relaxed text-muted-foreground"
                >
                  {h}
                </li>
              ))}
            </ul>
          </li>
        ))}
      </ol>
    </section>
  );
}
