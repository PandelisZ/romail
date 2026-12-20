import feed from "../../appcast.xml?raw";
export const repo = "https://github.com/PandelisZ/romail";
const latest = feed.split("<item>")[1]?.split("</item>")[0] ?? "";
export const minimum = latest
  .match(/<sparkle:minimumSystemVersion>([\d.]+)</)?.[1]
  ?.replace(/\.0$/, "");
if (!minimum) throw new Error("Missing macOS requirement in appcast.xml");
export const version = latest.match(
  /<sparkle:shortVersionString>([\d.]+)</,
)?.[1];
if (!version) throw new Error("Missing release version in appcast.xml");
export const download =
  repo + "/releases/download/v" + version + "/Romail-" + version + ".dmg";
export const release = repo + "/releases/tag/v" + version;
