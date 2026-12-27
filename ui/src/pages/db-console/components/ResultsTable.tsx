import { Alert, DataTable, type DataTableColumn, Text } from "@octofhir/ui-kit";
import { CircleAlert as CircleExclamation, Info as CircleInfo } from "lucide-react";
import { memo, type ReactNode, useMemo, useState } from "react";
import type { SqlResponse, SqlValue } from "@/shared/api/types";
import classes from "../DbConsolePage.module.css";
import { JsonCellViewer } from "./JsonCellViewer";
import { cellMatches, inferColumnType } from "./resultExport";

interface ResultsTableProps {
  data: SqlResponse | undefined;
  error: Error | null;
  isPending: boolean;
  /** Case-insensitive substring filter applied across all cells of a row. */
  filter?: string;
  maxHeight?: number | string;
}

function renderCellValue(value: SqlValue): ReactNode {
  if (value === null) {
    return <span className={classes.cellNull}>NULL</span>;
  }
  if (typeof value === "object") {
    return <JsonCellViewer value={value} />;
  }
  if (typeof value === "boolean") {
    return (
      <span className={value ? classes.cellBoolTrue : classes.cellBoolFalse}>
        {value.toString()}
      </span>
    );
  }
  if (typeof value === "number") {
    return <span className={classes.cellNumber}>{String(value)}</span>;
  }
  return String(value);
}

export const ResultsTable = memo(function ResultsTable({
  data, error, isPending, filter, maxHeight,
}: ResultsTableProps) {
  const term = filter?.trim().toLowerCase() ?? "";

  const filteredRows = useMemo(() => {
    if (!data) return [];
    if (!term) return data.rows;
    return data.rows.filter((row) => row.some((cell) => cellMatches(cell, term)));
  }, [data, term]);

  const columns = useMemo<DataTableColumn<SqlValue[]>[]>(() => {
    if (!data) return [];
    return data.columns.map((name, index) => ({
      id: String(index),
      header: (
        <span className={classes.colHead}>
          <span className={classes.colName}>{name}</span>
          <span className={classes.colType}>{inferColumnType(data.rows, index)}</span>
        </span>
      ),
      cell: (row) => renderCellValue(row[index]),
      width: 180,
    }));
  }, [data]);

  if (isPending) {
    return (
      <Text c="dimmed" ta="center" py="xl" size="sm">
        Executing query…
      </Text>
    );
  }

  if (error) {
    return (
      <Alert icon={<CircleExclamation size={16} />} color="fire" title="Query Error">
        {error.message}
      </Alert>
    );
  }

  if (!data) {
    return (
      <Text c="dimmed" ta="center" py="xl" size="sm">
        Run a query to see results
      </Text>
    );
  }

  if (data.rowCount === 0) {
    return (
      <Alert icon={<CircleInfo size={16} />} color="primary">
        Query executed successfully. No rows returned.
      </Alert>
    );
  }

  if (term && filteredRows.length === 0) {
    return (
      <Text c="dimmed" ta="center" py="xl" size="sm">
        No rows match “{filter}”
      </Text>
    );
  }

  // A new filter starts on page one, even if the previous page no longer exists.
  return <ResultPages key={term} rows={filteredRows} columns={columns} maxHeight={maxHeight} />;
});

const PAGE_SIZE = 50;

function ResultPages({ rows, columns, maxHeight }: {
  rows: SqlValue[][];
  columns: DataTableColumn<SqlValue[]>[];
  maxHeight?: number | string;
}) {
  const [pagination, setPagination] = useState({ pageIndex: 0, pageSize: PAGE_SIZE });
  const start = pagination.pageIndex * pagination.pageSize;
  const visible = useMemo(() => rows.slice(start, start + PAGE_SIZE), [rows, start]);

  return (
    <DataTable
      key={start}
      aria-label="SQL query results"
      className={classes.resultGrid}
      columns={columns}
      data={visible}
      rowCount={rows.length > PAGE_SIZE ? rows.length : undefined}
      pagination={rows.length > PAGE_SIZE ? pagination : undefined}
      onPaginationChange={setPagination}
      stickyHeader
      fillHeight
      maxHeight={maxHeight}
    />
  );
}
