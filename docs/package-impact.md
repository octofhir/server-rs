# Review local records before an implementation guide upgrade

Package impact runs a read-only background review of a limited set of records against
one profile in two installed versions of the same guide. It leaves stored resources,
installed packages, package priorities and the live validator unchanged. Applying
an upgrade, fixing records and rolling back are separate operations.

## Access and prerequisites

The feature is **off by default**. An operator must explicitly set
`packages.impact_enabled = true` in the server configuration to allow reviews.
The examples below are illustrative and use fictional packages and IDs.

- Sign in as an active user with the `admin` or `superuser` role through an active
  client. The server requires unrestricted wildcard read and search permission
  such as `user/*.rs` or a broader wildcard grant allowed by the client. Anonymous
  access, service credentials alone, patient or encounter context, launch scopes,
  filtered grants and resource-specific grants are insufficient. Adding a broad
  grant alongside a restricted resource grant does not bypass these checks.
- Install two distinct, exact versions of the same package and the required
  pinned profile dependencies in the server's PostgreSQL package catalog. Both
  guides must match the server's FHIR release. Each root package must contain
  exactly one matching constraint profile with the same canonical URL and
  resource type. Use the URL without a `|version` suffix.
- The review reads the two package graphs in one read-only, repeatable-read
  transaction. It never installs missing packages or fetches them from a registry.
  A root dependency pin takes precedence over a transitive pin. Unresolved pin
  conflicts or missing dependency manifests fail the review. Older installations
  with missing manifest metadata may need to be reinstalled separately.

## In the console

1. Open **Packages → Compare**, select the package and two installed versions,
   then choose **Compare**. A structural comparison can use registry versions,
   but a record review requires both versions to be installed locally.
2. Under **Review local records**, choose a shared profile. Verify the displayed
   canonical URL, resource type and upgrade direction. Set a limit from 1 to 500
   records. The console starts at 100.
3. Choose **Start review**. This is the only step that starts revalidation.
   The console polls approximately every two seconds. Use **Cancel review** to
   stop the job. Leaving the view stops local monitoring and can lose the job
   reference while the server continues working.
4. When the job completes, expand **Affected records** to inspect local IDs,
   issue codes and paths. Check both truncation indicators before interpreting
   the results.
5. Use **Preview rollback** to reverse the comparison. Compare again and run
   a new review to see which current records would fail under the earlier
   profile. This action leaves both packages and the active validator intact.
   A reverse review cannot recover overwritten data.

## HTTP example

Send the following JSON with an authorized session and `Content-Type: application/json`
to `POST /api/packages/impact`. All five fields are required. The request contains
only package selectors, a profile, a resource type and a limit. Resource bodies
and arbitrary search filters are not accepted.

```json
{
  "old": "example.guide@1.0.0",
  "new": "example.guide@2.0.0",
  "resourceType": "Patient",
  "profile": "https://example.org/StructureDefinition/example-patient",
  "limit": 3
}
```

An HTTP `202 Accepted` response returns a job report with `status` set to
`queued`, a UUID, zero counts and an empty `affected` list. Keep the UUID for
the current session. Acceptance does not guarantee that the profile or its
dependencies can be loaded.

Poll `GET /api/packages/impact/{id}` while the status is `queued` or `running`.
For example, a completed response might look like this.

```json
{
  "id": "800a73e6-45b4-49b3-8db8-263d667cf760",
  "status": "completed",
  "summary": {
    "total": 3,
    "previouslyValid": 2,
    "newlyInvalid": 1,
    "newlyValid": 1,
    "unchangedValid": 1,
    "unchangedInvalid": 0,
    "unresolved": 0
  },
  "affected": [
    {
      "id": "synthetic-001",
      "status": "newly_invalid",
      "issues": [
        { "side": "after", "code": "required", "path": ["Patient", "name"] }
      ]
    }
  ],
  "truncated": true,
  "reportsTruncated": false
}
```

Stop polling on `completed`, `failed` or `cancelled`. Only a completed report
contains assessment results. A failed job may include a short `error` string.
Use `DELETE /api/packages/impact/{id}` to request cancellation. This returns
a `cancelled` report and clears any results for that job.

## Interpreting a report

The server searches one page of authorized records of the selected type in
`_id` order. It checks read permission on each snapshot, including any extra
row used to detect truncation. It assesses every selected record against the
explicit profile, even if the record does not declare it in `meta.profile`.
Both validations use the same resource snapshot. Repeating a review with the
same limit can select the same records. There is no paging through the full
dataset or random sampling.

- `previouslyValid` counts records valid under the old guide. It overlaps the
  outcome counts. The other five outcome counts sum to `total`.
- `newlyInvalid` counts regressions. `newlyValid` counts records that now pass.
  `unchangedValid` and `unchangedInvalid` describe the two stable outcomes.
  `unresolved` means a comparison could not be established. Investigate these
  records separately before deciding whether to upgrade.
- `truncated` means additional records were left unchecked. In the example,
  one of three reviewed records regressed and more records remain.
- `reportsTruncated` means some details were omitted. The report lists up to
  100 newly invalid or unresolved records and up to 10 issues per listed record.
  Paths contain at most 32 components. A `?` can stand for a redacted component.
  The summary covers all assessed records even when details are limited.

## Operational limits and privacy

Jobs and results live in memory on one server instance. Direct follow-up requests
to the same instance with the same issuer, user and client and all original
scopes. The delegated authorization can expire before the retention period
ends. A restart loses the job. Each instance allows one active review, up to
32 retained jobs, a three-minute review timeout and ten minutes of retention after the worker ends.
Each package graph is limited to 128 packages, 10,000 StructureDefinitions and
64 MiB of serialized definition data. Dependency metadata is limited to 64 KiB
per package. The selected JSON including the lookahead row must fit within
32 MiB before per-record parsing. The search itself can materialize larger
rows before this check.

A completed report describes the package snapshot taken when the job ran.
The graphDigest field contains the SHA-256 digest of both ordered profile graphs,
including exact dependency pins and definition content. After reinstalling a
package, run a fresh review and verify the digest even if its version is unchanged.
Reading a saved result does not reload the package catalog.

The server checks ownership and access on follow-up requests. Before releasing
a completed report it repeats the authorized search on the primary and checks the selected
resource IDs, version IDs and truncation state. A changed selection returns
HTTP `409`. Start a fresh review. A `409` at submission means the instance is
busy or at capacity. A `401` or `403` calls for checking authentication,
permissions and the feature setting. An unavailable or unowned job can return
`404`.

Report responses use `Cache-Control: no-store`. The console keeps results in
component memory and excludes them from its query cache. Reports omit resource
bodies, clinical field values and free-text validation messages. **Local IDs and
validation outcomes remain sensitive.** Keep reports out of public tickets,
logs and shared screenshots.

For an isolated restore of previously installed versions, see
[Rehearse a package catalog rollback](package-catalog-recovery.md).
