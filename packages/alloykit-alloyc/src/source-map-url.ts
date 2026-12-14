/** Extract only a standalone final directive. A lookalike in JS must stay intact. */
export function splitSourceMapComment(code: string): { code: string; url?: string } {
  if (!code.includes("sourceMappingURL")) return { code };
  const end = code.trimEnd();
  const start = Math.max(
    end.lastIndexOf("\n"),
    end.lastIndexOf("\r"),
    end.lastIndexOf("\u2028"),
    end.lastIndexOf("\u2029"),
  ) + 1;
  const match = /^[ \t]*\/\/[#@][ \t]*sourceMappingURL[ \t]*=[ \t]*([^\s'"`]+)$/.exec(end.slice(start));
  return match ? { code: code.slice(0, start), url: match[1]! } : { code };
}

/** Return the JSON payload of a UTF-8 Source Map data URL. */
export function decodeInlineSourceMap(url: string): string {
  const header = /^data:application\/json(?:;charset=utf-8)?(;base64)?,/i.exec(url);
  if (!header) throw new TypeError("Expected a JSON source map data URL");
  try {
    const payload = decodeURIComponent(url.slice(header[0].length));
    const json = header[1] ? Buffer.from(payload, "base64").toString("utf8") : payload;
    JSON.parse(json);
    return json;
  } catch (cause) {
    throw new TypeError("Invalid inline source map", { cause });
  }
}

export function inlineSourceMapUrl(mapJson: string): string {
  return "data:application/json;charset=utf-8;base64," + Buffer.from(mapJson, "utf8").toString("base64");
}
