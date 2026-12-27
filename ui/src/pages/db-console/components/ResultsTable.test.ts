import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { ResultsTable } from "./ResultsTable";

describe("SQL result grid", () => {
  const toJSON = vi.fn(() => ({ nested: "test" }));
  const data = {
    columns: ["id", "payload"],
    rows: Array.from({ length: 1000 }, (_, index) => [
      `patient-${index}`,
      { resourceType: "Patient", toJSON },
    ]),
    rowCount: 1000,
    executionTimeMs: 2,
  };
  const render = (filter = "") => renderToStaticMarkup(
    createElement(ResultsTable, { data, filter, error: null, isPending: false })
  );

  it("mounts only the first page without serializing JSON", () => {
    toJSON.mockClear();
    const html = render();
    expect(html.match(/<details/g)).toHaveLength(50);
    expect(html).toContain("patient-49");
    expect(html).not.toContain("patient-50");
    expect(html).toContain("1–50 of 1000");
    expect(toJSON).not.toHaveBeenCalled();
  });

  it("filters across pages before slicing the rows", () => {
    const html = render("PATIENT-999");
    expect(html).toContain("patient-999");
    expect(html.match(/<details/g)).toHaveLength(1);
    expect(html).not.toContain("Next");
  });
});
