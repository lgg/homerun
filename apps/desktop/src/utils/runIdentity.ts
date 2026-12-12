export function canonicalRunUrl(value?: string | null): string | null {
  if (!value) return null;
  try {
    const url = new URL(value);
    if (
      url.protocol !== "https:" ||
      url.hostname !== "github.com" ||
      url.username ||
      url.password ||
      url.port
    ) {
      return null;
    }
    const match = /^\/([^/]+)\/([^/]+)\/actions\/runs\/(\d+)(?:\/job\/([0-9]+))?$/.exec(
      url.pathname,
    );
    if (!match) return null;
    const runId = match[3].replace(/^0+/, "");
    if (!runId || (match[4] && !match[4].replace(/^0+/, ""))) return null;
    return (
      "https://github.com/" +
      match[1].toLowerCase() +
      "/" +
      match[2].toLowerCase() +
      "/actions/runs/" +
      runId
    );
  } catch {
    return null;
  }
}
