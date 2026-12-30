import { groupChangelogEntries, releases } from "@/lib/data";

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
        {releases.map((r) => {
          const groups = groupChangelogEntries(r.entries);
          return (
            <li
              key={r.version}
              className="grid gap-3 border-t border-border py-6 first:border-t-0 first:pt-0 md:grid-cols-[7rem_1fr] md:gap-8"
            >
              <div className="flex items-baseline gap-2 md:flex-col md:items-start md:gap-0.5">
                <span className="font-mono text-sm font-medium">{r.version}</span>
                <span className="text-xs text-muted-foreground">{r.date}</span>
              </div>
              <div className="space-y-4">
                {groups.map((group) => {
                  const headingId = `changelog-${r.version}-${group.category}`;
                  return (
                    <div key={group.category} aria-labelledby={headingId}>
                      <h3
                        id={headingId}
                        className="mb-1.5 font-mono text-[11px] font-medium tracking-[0.08em] text-foreground/80 uppercase"
                      >
                        {group.label}
                      </h3>
                      <ul className="list-disc space-y-1.5 pl-4 marker:text-muted-foreground/60">
                        {group.items.map((item) => (
                          <li
                            key={item.text}
                            className="text-sm leading-relaxed text-muted-foreground"
                          >
                            {item.text}
                          </li>
                        ))}
                      </ul>
                    </div>
                  );
                })}
              </div>
            </li>
          );
        })}
      </ol>
    </section>
  );
}
