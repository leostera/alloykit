// Same in-process API for all three runtimes. HTTP would hide HEAD body errors.
import app from "./app.mjs";

export const call = typeof app === "function"
  ? request => app.prototype.fetch.call({}, request)
  : request => app.fetch(request);

export async function check(probes) {
  const rows = [];
  for (const probe of probes) {
    try {
      const request = new Request("http://localhost" + probe.path, {
        method: probe.method, headers: probe.headers, body: probe.body,
      });
      const response = await call(request);
      const body = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(await response.arrayBuffer());
      rows.push({ status: response.status, headers: [...response.headers.entries()], body });
    } catch (error) {
      rows.push({ threw: String(error) });
    }
  }
  return rows;
}

export default {
  async fetch(request) {
    return Response.json(await check(await request.json()));
  },
};
