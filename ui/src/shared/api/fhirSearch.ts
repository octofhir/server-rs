import type { FhirBundle } from "./types";

export type FhirSearchParams = Record<string, string | number | boolean | string[] | undefined>;

// Repeated FHIR parameters are separate conditions. Keep arrays in the query
// key too, since URLSearchParams itself serializes to {} in TanStack Query.
export function parseFhirSearch(text: string): FhirSearchParams {
  const params: Record<string, string[]> = Object.create(null);
  for (const [key, value] of new URLSearchParams(text.trim())) {
    if (key) (params[key] ??= []).push(value);
  }
  return params;
}

export function encodeFhirSearch(params: FhirSearchParams): string {
  const query = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) {
    if (value === undefined) continue;
    if (Array.isArray(value)) {
      for (const entry of value) query.append(key, entry);
    } else {
      query.append(key, String(value));
    }
  }
  return query.toString();
}

export type BundleRelation = "first" | "prev" | "previous" | "next" | "last";

export function bundleLink(bundle: FhirBundle | undefined, relation: BundleRelation) {
  const links = bundle?.link;
  if (relation === "prev" || relation === "previous") {
    return links?.find((link) => link.relation === "previous")?.url
      || links?.find((link) => link.relation === "prev")?.url;
  }
  return links?.find((link) => link.relation === relation)?.url;
}
