import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";
import { JsonEditor } from "./JsonEditor";

vi.mock("@octofhir/ui-kit", () => ({ useColorScheme: () => ({ colorScheme: "light" }) }));
vi.mock("./theme", () => ({
  ensureOctofhirThemes: vi.fn(),
  OCTOFHIR_THEME_DARK: "dark",
  OCTOFHIR_THEME_LIGHT: "light",
}));
vi.mock("@monaco-editor/react", () => ({
  default: ({ onValidate }: { onValidate: (markers: { message: string }[]) => void }) => {
    onValidate([{ message: "Invalid JSON" }, { message: "Unexpected token" }]);
    onValidate([]);
    return null;
  },
}));

it("forwards the first Monaco validation error and clears it after a correction", () => {
  const onValidationError = vi.fn();
  renderToStaticMarkup(createElement(JsonEditor, { onValidationError }));
  expect(onValidationError.mock.calls).toEqual([["Invalid JSON"], [undefined]]);
});
