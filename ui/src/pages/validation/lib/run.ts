import { fhirClient, HttpError } from "@/shared/api/fhirClient";
import { parseFhirSearch } from "@/shared/api/fhirSearch";
import { serverApi } from "@/shared/api/serverApi";
import type { FhirOperationOutcome, FhirResource, PackageInfo } from "@/shared/api/types";

export interface ProfileHit {
  url: string;
  name: string;
  packageName: string;
  packageVersion: string;
}

/** Constraint StructureDefinitions on resources, searched across installed packages. */
export async function searchProfiles(packages: PackageInfo[], query: string): Promise<ProfileHit[]> {
  const results = await Promise.allSettled(
    packages.map(async (pkg) => {
      const response = await serverApi.getPackageResources(pkg.name, pkg.version, {
        resourceType: "StructureDefinition",
        search: query.replace(/\s+/g, "") || undefined,
        limit: 30,
      });
      return response.resources.flatMap((resource) =>
        resource.url && resource.derivation === "constraint" && resource.kind === "resource"
          ? [{ url: resource.url, name: resource.name ?? resource.url, packageName: pkg.name, packageVersion: pkg.version }]
          : []
      );
    })
  );
  return results
    .flatMap((result) => (result.status === "fulfilled" ? result.value : []))
    .sort((a, b) => a.name.localeCompare(b.name))
    .slice(0, 60);
}

/** The resource type a profile constrains (`StructureDefinition.type`). */
export async function profileType(hit: ProfileHit): Promise<string | undefined> {
  const definition = await serverApi.getPackageResourceContent(hit.packageName, hit.packageVersion, hit.url);
  const type = (definition as { type?: unknown } | undefined)?.type;
  return typeof type === "string" ? type : undefined;
}

export interface Issue {
  severity: "fatal" | "error" | "warning" | "information";
  message: string;
  expression?: string;
}

export interface ResourceResult {
  id: string;
  issues: Issue[];
}

export interface RunOptions {
  type: string;
  profile?: string;
  /** FHIR search parameters narrowing the sample, e.g. `_tag=demo-data`. */
  query: string;
  limit: number;
  signal: AbortSignal;
  onFetched: (count: number) => void;
  onResult: (result: ResourceResult) => void;
}

const PAGE = 100;
const CONCURRENCY = 6;

function isValidIssue(issue: FhirOperationOutcome["issue"][number]): boolean {
  return !!issue &&
    ["information", "success", "warning", "error", "fatal"].includes(issue.severity) &&
    typeof issue.code === "string" && issue.code.length > 0 &&
    (issue.diagnostics == null || typeof issue.diagnostics === "string") &&
    (issue.details?.text == null || typeof issue.details.text === "string") &&
    (issue.expression == null || (Array.isArray(issue.expression) &&
      issue.expression.every((part) => typeof part === "string")));
}

function outcomeIssues(outcome: FhirOperationOutcome | undefined): Issue[] {
  if (outcome?.resourceType !== "OperationOutcome" || !Array.isArray(outcome.issue) ||
      !outcome.issue.length || !outcome.issue.every(isValidIssue)) {
    return [{ severity: "fatal", message: "Invalid response from $validate. Expected an OperationOutcome with issues." }];
  }
  return outcome.issue
    .filter((issue) => !["information", "success"].includes(issue.severity))
    .map((issue) => ({
      severity: issue.severity,
      message: issue.diagnostics ?? issue.details?.text ?? issue.code ?? "Issue",
      expression: issue.expression?.[0],
    }));
}

async function validateOne(resource: FhirResource, profile: string | undefined, signal: AbortSignal): Promise<Issue[]> {
  const query = profile ? `?profile=${encodeURIComponent(profile)}` : "";
  try {
    const response = await fhirClient.rawRequest("POST", `/fhir/${resource.resourceType}/$validate${query}`, resource, {
      signal,
      headers: { "Content-Type": "application/fhir+json", Accept: "application/fhir+json" },
    });
    return outcomeIssues(response.data as FhirOperationOutcome);
  } catch (error) {
    if (signal.aborted) return [];
    if (error instanceof HttpError && (error.response.data as FhirOperationOutcome | null)?.resourceType === "OperationOutcome") {
      const issues = outcomeIssues(error.response.data as FhirOperationOutcome);
      if (issues.some((issue) => issue.severity === "fatal" || issue.severity === "error")) return issues;
    }
    return [{ severity: "fatal", message: error instanceof Error ? error.message : "Validation request failed" }];
  }
}

/** Keep at most one page in memory and stop issuing work as soon as the run is cancelled. */
export async function runValidation(options: RunOptions): Promise<void> {
  const { signal, limit, type } = options;
  const params = parseFhirSearch(options.query);
  let fetched = 0;
  let offset = 0;
  while (fetched < limit && !signal.aborted) {
    const count = Math.min(PAGE, limit - fetched);
    const bundle = await fhirClient.search(type, {
      ...params,
      _count: String(count),
      _offset: String(offset),
    }, signal).catch((error) => {
      if (!signal.aborted) throw error;
    });
    if (!bundle || signal.aborted) return;

    const resources = (bundle.entry ?? [])
      .filter((entry) => (!entry.search?.mode || entry.search.mode === "match") && entry.resource?.resourceType === type)
      .flatMap((entry) => entry.resource ? [entry.resource] : [])
      .slice(0, count);
    if (!resources.length) return;
    fetched += resources.length;
    options.onFetched(fetched);
    let next = 0;
    const worker = async () => {
      while (!signal.aborted && next < resources.length) {
        const resource = resources[next++];
        const issues = await validateOne(resource, options.profile, signal);
        if (!signal.aborted) options.onResult({ id: resource.id ?? "", issues });
      }
    };
    await Promise.all(Array.from({ length: Math.min(CONCURRENCY, resources.length) }, worker));
    if (!bundle.link?.some((link) => link.relation === "next")) return;
    offset += resources.length;
  }
}

export interface IssueGroup {
  key: string;
  severity: Issue["severity"];
  message: string;
  expression?: string;
  resourceIds: string[];
}

/** Array indexes vary per resource; group `name[2].given` with `name[0].given`. */
function pathShape(expression: string | undefined): string | undefined {
  return expression?.replace(/\[\d+\]/g, "[n]");
}

const SEVERITY_ORDER: Record<Issue["severity"], number> = { fatal: 0, error: 1, warning: 2, information: 3 };

export function groupIssues(results: ResourceResult[]): IssueGroup[] {
  const groups = new Map<string, { group: IssueGroup; seen: Set<string> }>();
  for (const result of results) {
    for (const issue of result.issues) {
      const expression = pathShape(issue.expression);
      const key = `${issue.severity}|${expression ?? ""}|${issue.message}`;
      let entry = groups.get(key);
      if (!entry) {
        const group = { key, severity: issue.severity, message: issue.message, expression, resourceIds: [] };
        entry = { group, seen: new Set() };
        groups.set(key, entry);
      }
      if (!entry.seen.has(result.id)) {
        entry.seen.add(result.id);
        entry.group.resourceIds.push(result.id);
      }
    }
  }
  return Array.from(groups.values(), ({ group }) => group).sort(
    (a, b) => SEVERITY_ORDER[a.severity] - SEVERITY_ORDER[b.severity] || b.resourceIds.length - a.resourceIds.length
  );
}
