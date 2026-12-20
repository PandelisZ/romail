import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import entries from "../src/changelog.json" with { type: "json" };

const pages = JSON.parse(
  execFileSync(
    "gh",
    [
      "api",
      "--paginate",
      "--slurp",
      "repos/PandelisZ/romail/releases?per_page=100",
    ],
    { encoding: "utf8", maxBuffer: 16 * 1024 * 1024 },
  ),
);
const releases = new Map(
  pages
    .flat()
    .filter((r) => !r.draft && !r.prerelease)
    .map((r) => [r.tag_name, r]),
);
if (!releases.size) throw new Error("No published releases returned");
const seen = new Set();
const issues = [];
for (const entry of entries) {
  const tag = "v" + entry.version;
  const release = releases.get(tag);
  if (!release) issues.push("No public stable release for " + tag);
  if (seen.has(tag)) issues.push("Duplicate " + tag);
  seen.add(tag);
  if (release && release.published_at.slice(0, 10) !== entry.date)
    issues.push("Check publication date for " + tag);
  if (
    !entry.alt ||
    !existsSync(
      new URL("../../docs/screenshots/" + entry.image, import.meta.url),
    )
  )
    issues.push("Check screenshot for " + tag);
}
for (const [tag, release] of releases) {
  if (!seen.has(tag))
    issues.push(
      "Missing " + tag + " " + release.published_at + " " + release.html_url,
    );
}
if (issues.length) {
  console.error(issues.join("\n"));
  process.exitCode = 1;
} else
  console.log("Changelog covers all " + seen.size + " published releases.");
