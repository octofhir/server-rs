import { afterEach, describe, expect, it, vi } from "vitest";
import { runValidation, type ResourceResult } from "./run";

const patient = { resourceType: "Patient", id: "one" };
const page = { resourceType: "Bundle", type: "searchset", entry: [{ resource: patient }] };
const ok = { resourceType: "OperationOutcome", issue: [{ severity: "information", code: "informational" }] };

function setup(query = "") {
  const controller = new AbortController();
  const results: ResourceResult[] = [];
  const onFetched = vi.fn();
  const run = () => runValidation({
    type: "Patient", query, limit: 200, signal: controller.signal, onFetched,
    onResult: (result) => results.push(result),
  });
  return { controller, results, onFetched, run };
}

afterEach(() => { vi.unstubAllGlobals(); });

describe("validation requests", () => {
  it.each(["search", "validate"])("aborts an outstanding %s without emitting a result", async (stage) => {
    const { run, controller, results, onFetched } = setup();
    let signal: AbortSignal | undefined;
    vi.stubGlobal("fetch", vi.fn(async (_url, options) => {
      if (stage === "validate" && options.method === "GET") return Response.json(page);
      signal = options.signal;
      controller.abort();
      return Response.json(stage === "search" ? page : ok);
    }));
    await run();
    expect(signal?.aborted).toBe(true);
    expect(results).toEqual([]);
    if (stage === "search") expect(onFetched).not.toHaveBeenCalled();
  });

  it.each([null, {}, { resourceType: "OperationOutcome", issue: [] }, { ...ok, issue: [null] }])(
    "does not accept malformed success %j", async (body) => {
      const { run, results } = setup();
      vi.stubGlobal("fetch", vi.fn().mockResolvedValueOnce(Response.json(page))
        .mockResolvedValueOnce(Response.json(body)));
      await run();
      expect(results[0].issues[0]?.severity).toBe("fatal");
    });

  it("keeps both date bounds when applying validation page limits", async () => {
    const { run } = setup("?date=ge2025-01-01&date=lt2026-01-01&_count=500");
    const fetch = vi.fn().mockResolvedValueOnce(Response.json(page)).mockResolvedValueOnce(Response.json(ok));
    vi.stubGlobal("fetch", fetch);
    await run();
    const params = new URL(fetch.mock.calls[0][0], "https://example.org").searchParams;
    expect(params.getAll("date")).toEqual(["ge2025-01-01", "lt2026-01-01"]);
    expect(params.getAll("_count")).toEqual(["100"]);
  });

  it("reads short pages without counting included resources or skipping matches", async () => {
    const { run, results } = setup();
    const first = { ...page, link: [{ relation: "next", url: "/fhir/Patient?_offset=1" }],
      entry: [...page.entry, { resource: { ...patient, id: "other" }, search: { mode: "include" } }] };
    const second = { ...page, entry: [{ resource: { ...patient, id: "two" } }] };
    const fetch = vi.fn().mockResolvedValueOnce(Response.json(first))
      .mockResolvedValueOnce(Response.json(ok)).mockResolvedValueOnce(Response.json(second))
      .mockResolvedValueOnce(Response.json(ok));
    vi.stubGlobal("fetch", fetch);
    await run();
    expect(fetch.mock.calls[2][0]).toContain("_offset=1");
    expect(results).toEqual([{ id: "one", issues: [] }, { id: "two", issues: [] }]);
  });

  it("does not leave workers running after a search failure", async () => {
    const { run, results } = setup();
    const first = { ...page, link: [{ relation: "next", url: "/fhir/Patient?_offset=1" }] };
    vi.stubGlobal("fetch", vi.fn().mockResolvedValueOnce(Response.json(first))
      .mockResolvedValueOnce(Response.json(ok)).mockRejectedValueOnce(new Error("Search failed")));
    await expect(run()).rejects.toThrow("Search failed");
    expect(results).toEqual([{ id: "one", issues: [] }]);
  });

  it("distinguishes validation errors from informational success", async () => {
    const { run, results } = setup();
    const issue = { severity: "error", code: "invalid", diagnostics: "Bad date" };
    vi.stubGlobal("fetch", vi.fn().mockResolvedValueOnce(Response.json(page))
      .mockResolvedValueOnce(Response.json({ ...ok, issue: [issue] }, { status: 422 })));
    await run();
    expect(results[0].issues).toMatchObject([{ severity: "error", message: "Bad date" }]);
  });
});
