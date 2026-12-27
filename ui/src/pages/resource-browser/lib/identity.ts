import { assertFhirResource, isFhirResource } from "@/shared/api/guards";
import type { FhirBundle, FhirResource } from "@/shared/api/types";

// Selection is keyed by ID within a single type. Included resources may share
// that ID or even be of the same type as the searched resource.
export function browserRows(bundle: FhirBundle | null, type: string | null) {
  const seen = new Set<string>();
  const rows: { id: string; resource: FhirResource }[] = [];
  for (const { resource, search } of bundle?.entry ?? []) {
    if (search?.mode && search.mode !== "match") continue;
    if (!isFhirResource(resource) || resource.resourceType !== type) continue;
    const id = resource.id;
    if (!id || seen.has(id)) continue;
    seen.add(id);
    rows.push({ id, resource });
  }
  return rows;
}

export function parseEditedResource(text: string, type: string | null, id: string | null) {
  const resource = assertFhirResource(JSON.parse(text), "Resource editor save");
  if (!type || !id || resource.resourceType !== type || resource.id !== id) {
    throw new Error("The resource type and ID must match the resource open in the editor.");
  }
  return resource;
}
