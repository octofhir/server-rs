import { describe, expect, it } from "vitest";
import { browserRows, parseEditedResource } from "./identity";

describe("resource browser identity", () => {
  const patient = { resourceType: "Patient", id: "1" };
  const observation = { resourceType: "Observation", id: "1" };

  it("keeps selection scoped to distinct matches of the requested type", () => {
    const rows = browserRows({
      resourceType: "Bundle", type: "searchset", entry: [
        { resource: patient, search: { mode: "include" } },
        { resource: patient },
        { resource: observation, search: { mode: "match" } },
        { resource: observation },
        { resource: { ...observation, id: "2" }, search: { mode: "include" } },
        { resource: { ...observation, id: "3" }, search: { mode: "outcome" } },
      ],
    }, "Observation");
    expect(rows).toEqual([{ id: "1", resource: observation }]);
  });

  it("only allows the routed resource to be saved", () => {
    const parse = (value: unknown) => parseEditedResource(JSON.stringify(value), "Patient", "1");
    expect(parse(patient)).toEqual(patient);
    expect(() => parse(observation)).toThrow(/must match/);
    expect(() => parse({ ...patient, id: "2" })).toThrow(/must match/);
    expect(() => parse({ resourceType: "Patient" })).toThrow(/must match/);
  });
});
