import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { afterEach, describe, expect, it, vi } from "vitest";
import { fhirClient, FhirClient } from "./fhirClient";
import { bundleLink, parseFhirSearch } from "./fhirSearch";
import { resourceSearchOptions } from "./hooks/useFhirQueries";

const bundle = { resourceType: "Bundle" as const, type: "searchset", total: 7 };
const range = "?date=ge2025-01-01&date=lt2026-01-01";
afterEach(() => vi.unstubAllGlobals());

describe("FHIR search", () => {
  it.each([fhirClient, new FhirClient("/fhir")])("sends both bounds without joining them", async (client) => {
    const fetch = vi.fn().mockResolvedValue(Response.json(bundle));
    vi.stubGlobal("fetch", fetch);
    await client.search("Observation", { ...parseFhirSearch(range), _count: 50, unused: undefined });
    const query = new URL(fetch.mock.calls[0][0], "https://example.org").searchParams;
    expect(query.getAll("date")).toEqual(["ge2025-01-01", "lt2026-01-01"]);
    expect(query.get("_count")).toBe("50");
    expect(query.has("unused")).toBe(false);
  });

  it("keeps the lower bound in the query cache key", async () => {
    const client = new QueryClient();
    const key = (text: string) => resourceSearchOptions("Observation", parseFhirSearch(text)).queryKey;
    client.setQueryData(key(range), bundle);
    expect(client.getQueryData(key(range.replace("2025", "2024")))).toBeUndefined();
    client.clear();
  });

  it.each(["prev", "previous"])("follows %s on the local host", async (relation) => {
    const url = "http://internal/fhir/Observation?_offset=1&date=ge2025&date=lt2026";
    const page = { ...bundle, link: [{ relation, url }] };
    expect(bundleLink(page, "previous")).toBe(url);
    const fetch = vi.fn().mockResolvedValue(Response.json(bundle));
    vi.stubGlobal("fetch", fetch);
    expect(await fhirClient.followLink(page, "prev")).toEqual(bundle);
    expect(fetch.mock.calls[0][0]).toBe("/fhir/Observation?_offset=1&date=ge2025&date=lt2026");
  });

  it("ignores a late page when the user changes the filter", async () => {
    const client = new QueryClient();
    let finish!: (response: Response) => void;
    const late = new Promise<Response>((resolve) => { finish = resolve; });
    const fetch = vi.fn().mockReturnValueOnce(late).mockResolvedValueOnce(Response.json(bundle));
    vi.stubGlobal("fetch", fetch);
    const old = resourceSearchOptions("Observation", parseFhirSearch(range), "/fhir/Observation?_offset=10");
    const current = resourceSearchOptions("Observation", parseFhirSearch("status=final"));
    const observer = new QueryObserver(client, old);
    const unsubscribe = observer.subscribe(() => {});
    try {
      observer.setOptions(current);
      await client.fetchQuery(current);
      expect(fetch.mock.calls[0][1].signal.aborted).toBe(true);
      finish(Response.json({ ...bundle, total: 99 }));
      await late;
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(observer.getCurrentResult().data).toEqual(bundle);
      expect(client.getQueryData(old.queryKey)).toBeUndefined();
    } finally {
      unsubscribe();
      client.clear();
    }
  });
});
