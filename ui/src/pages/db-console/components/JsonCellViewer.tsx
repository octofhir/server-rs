import { memo, useState } from "react";
import classes from "../DbConsolePage.module.css";
import { highlightJson } from "./jsonHighlight";

interface JsonCellViewerProps {
  value: Record<string, unknown>;
}

export const JsonCellViewer = memo(function JsonCellViewer({ value }: JsonCellViewerProps) {
  const [open, setOpen] = useState(false);
  const label = Array.isArray(value)
    ? `Array [${value.length}]`
    : typeof value.resourceType === "string"
      ? value.resourceType
      : "JSON";

  return (
    <details className={classes.jsonCell} onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary>{label}</summary>
      {open && <pre>{highlightJson(JSON.stringify(value, null, 2))}</pre>}
    </details>
  );
});
