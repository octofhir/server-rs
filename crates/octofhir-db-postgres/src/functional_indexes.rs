//! Functional search indexes on the resource JSONB.
//!
//! Created once at bootstrap (after resource tables + the SearchParameter
//! registry are ready) for the configured `search.indexed_params`. Each index
//! matches the in-place predicate the search builder emits for that parameter,
//! so the planner uses it. No runtime/lazy creation.
//!
//! Plain `CREATE INDEX IF NOT EXISTS` (not CONCURRENTLY) is correct here: the
//! tables are empty and not yet serving traffic at bootstrap, so the brief
//! ACCESS EXCLUSIVE lock is free. A future runtime "add index on a live table"
//! path (DB console / suggest-index) should use CONCURRENTLY instead.

use octofhir_search::SearchParameterRegistry;
use octofhir_search::loader::ElementTypeResolver;
use octofhir_search::parameters::{ElementTypeHint, SearchParameterType};
use octofhir_search::sql_builder::{
    AnnotatedPath, build_jsonb_accessor, build_typed_extract_fn,
    composite_code_value_jsonpath_array, composite_token_containment_sql, date_lower_paths,
    date_upper_paths, extraction_paths, fhirpath_to_jsonb_path, fhirpath_to_jsonb_paths,
    paths_to_json, paths_to_jsonpath_array, quantity_paths_multi_valued,
};
use sqlx_core::sql_str::AssertSqlSafe;
use sqlx_postgres::PgPool;
use std::hash::{Hash, Hasher};
use tracing::{debug, info, warn};

/// Normalizes a scalar-or-array JSONB value to an array (null -> `[]`). Used by the
/// per-param typed extraction functions so a single element and an array of elements
/// are handled uniformly.
const FHIR_ARR_DDL: &str = "CREATE OR REPLACE FUNCTION fhir_arr(v jsonb) RETURNS jsonb \
     LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$ \
       SELECT CASE WHEN v IS NULL THEN '[]'::jsonb \
         WHEN jsonb_typeof(v)='array' THEN v ELSE jsonb_build_array(v) END; \
     $$;";

/// Numeric min/max hull, as a single `numrange`, over every `.value` scalar a quantity
/// jsonpath matches (e.g. all `component[*].valueQuantity.value`). The quantity-array
/// predicate overlaps this against the query range (`hull && q`) and ONE GiST index
/// backs it — half the write cost of separate min/max btrees (one `jsonb_path_query_array`
/// pass, one index). Returns NULL when there are no values, so a row with no matching
/// quantity is excluded (`NULL && q` is NULL/false) instead of matching an unbounded range.
/// IMMUTABLE so it is index-expression usable.
const FHIR_QTY_HULL_RANGE_DDL: &str = "CREATE OR REPLACE FUNCTION fhir_qty_hull_range(res jsonb, jp jsonpath) RETURNS numrange \
     LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$ \
       SELECT CASE WHEN min(x::numeric) IS NULL THEN NULL \
                   ELSE numrange(min(x::numeric), max(x::numeric), '[]') END \
       FROM jsonb_array_elements_text(jsonb_path_query_array(res, jp)) AS x; \
     $$;";

/// Numeric hull (`numrange(min,max,'[]')`) spanning EVERY value location matched by ANY
/// of `jps` — the array analogue of `fhir_qty_hull_range`, folding a quantity param's
/// top-level and `component[*]` locations into one range. Backs a GiST index the eq/ap
/// predicate probes as `fhir_qty_hull_range_arr(resource, <paths>) && numrange(lo,hi)`:
/// one selective range overlap that streams under LIMIT, replacing the qmax/qmin
/// `BitmapAnd` whose low-bound half matched most of the table. NULL when no value matches.
const FHIR_QTY_HULL_RANGE_ARR_DDL: &str = "CREATE OR REPLACE FUNCTION fhir_qty_hull_range_arr(res jsonb, jps jsonpath[]) RETURNS numrange \
     LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$ \
       SELECT CASE WHEN min(x::numeric) IS NULL THEN NULL \
                   ELSE numrange(min(x::numeric), max(x::numeric), '[]') END \
       FROM unnest(jps) AS jp \
       CROSS JOIN LATERAL jsonb_array_elements_text(jsonb_path_query_array(res, jp)) AS x; \
     $$;";

/// Distinct integer floors of every value matched by ANY of `jps` (NULL when none).
/// Backs a GIN index for the two-sided `eq`/`ap` window of a multi-valued quantity
/// param, probed as `fhir_qty_floor_buckets(resource, <paths>) && ARRAY[<floors>]`:
/// unlike the hull, it only matches rows holding a value near the window, not every
/// row whose values merely straddle it.
const FHIR_QTY_FLOOR_BUCKETS_DDL: &str = "CREATE OR REPLACE FUNCTION fhir_qty_floor_buckets(res jsonb, jps jsonpath[]) RETURNS numeric[] \
     LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$ \
       SELECT array_agg(DISTINCT floor(x::numeric)) \
       FROM unnest(jps) AS jp \
       CROSS JOIN LATERAL jsonb_array_elements_text(jsonb_path_query_array(res, jp)) AS x; \
     $$;";

/// Global numeric max (and min, below) of every `.value` scalar matched by ANY of
/// `jps` — folding a quantity param's top-level and `component[*]` value locations
/// into ONE scalar. Backs a single btree that the search predicate hits as
/// `fhir_qty_extract_max_numeric(resource, <paths>) > N` (exact for `some value > N`),
/// replacing the old per-location OR of a scalar btree and a component hull the
/// planner could not combine. Returns NULL when no value matches (row excluded).
const FHIR_QTY_EXTRACT_MAX_DDL: &str = "CREATE OR REPLACE FUNCTION fhir_qty_extract_max_numeric(res jsonb, jps jsonpath[]) RETURNS numeric \
     LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$ \
       SELECT max((x)::numeric) \
       FROM unnest(jps) AS jp \
       CROSS JOIN LATERAL jsonb_array_elements_text(jsonb_path_query_array(res, jp)) AS x; \
     $$;";

const FHIR_QTY_EXTRACT_MIN_DDL: &str = "CREATE OR REPLACE FUNCTION fhir_qty_extract_min_numeric(res jsonb, jps jsonpath[]) RETURNS numeric \
     LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$ \
       SELECT min((x)::numeric) \
       FROM unnest(jps) AS jp \
       CROSS JOIN LATERAL jsonb_array_elements_text(jsonb_path_query_array(res, jp)) AS x; \
     $$;";

/// Canonicalizes a single literal reference for indexing/matching: strips any
/// `/_history/<version>` suffix so a versioned reference (`Patient/1/_history/2`)
/// indexes and matches as its current-version form (`Patient/1`), per the FHIR
/// rule that search operates against the current version. Deliberately BASE-FREE:
/// the server base URL is NOT folded in here, so changing `base_url` or migrating
/// the database never invalidates the index (relative refs are base-independent;
/// absolute refs are kept verbatim). Relative/absolute equivalence is handled at
/// query time against the *current* base, not baked into stored index entries.
const FHIR_NORM_REF_DDL: &str = "CREATE OR REPLACE FUNCTION public.fhir_norm_ref(s text) RETURNS text \
     LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$ \
       SELECT regexp_replace(s, '/_history/.*$', ''); \
     $$;";

/// Reference flattener: like the `fhir_extract_text(jsonb, jsonpath[])` overload but
/// canonicalizes each matched `.reference` string via `fhir_norm_ref`. Used in BOTH
/// the reference functional GIN index and the query predicate, so the expressions are
/// identical and the planner uses the index. Base-free (see `fhir_norm_ref`).
const FHIR_EXTRACT_REF_DDL: &str = "CREATE OR REPLACE FUNCTION public.fhir_extract_ref(resource jsonb, paths jsonpath[]) \
     RETURNS text[] LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT AS $$ \
       SELECT nullif(array_agg(public.fhir_norm_ref(value #>> '{}')), '{}') \
       FROM unnest(paths) AS p \
       CROSS JOIN LATERAL jsonb_path_query(resource, p) AS value; \
     $$;";

/// Numeric hull (`numrange(min,max,'[]')`) of the canonical UCUM values recorded
/// at `paths` in a resource's `ucum` column (see `octofhir_search::ucum`). The hull
/// spans every canonical unit at those paths, so it only prefilters; the search
/// predicate rechecks path, unit and value per entry. NULL when nothing matches.
const FHIR_UCUM_HULL_DDL: &str = "CREATE OR REPLACE FUNCTION fhir_ucum_hull(ucum jsonb, paths text[]) RETURNS numrange \
     LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$ \
       SELECT CASE WHEN min(v) IS NULL THEN NULL ELSE numrange(min(v), max(v), '[]') END \
       FROM (SELECT (q->>'v')::numeric AS v FROM jsonb_array_elements(ucum) AS q \
             WHERE q->>'p' = ANY(paths)) AS canonical; \
     $$;";

/// Create functional search indexes for the configured parameters (each
/// `"ResourceType.code"`). Idempotent (`IF NOT EXISTS`); a missing table or
/// unknown parameter is skipped, not fatal. No runtime/lazy creation.
///
/// For "indexed" STRING params a per-param TYPE-AWARE flat extraction SQL function
/// is generated (via `resolver` for element cardinality) and used in BOTH the
/// functional GIN index and the query predicate (recorded on the registry's
/// `SearchParameter.typed_extract_fn`). On any failure it falls back to the generic
/// `fhir_extract_text` extraction.
pub async fn create_default_search_indexes(
    pool: &PgPool,
    registry: &SearchParameterRegistry,
    params: &[String],
    resolver: &dyn ElementTypeResolver,
) -> usize {
    // Ensure the array-normalization helper exists before any typed function uses it.
    if let Err(e) = sqlx_core::raw_sql::raw_sql(AssertSqlSafe((FHIR_ARR_DDL).to_string()))
        .execute(pool)
        .await
    {
        warn!(error = %e, "failed to create fhir_arr helper; typed string extraction disabled");
    }
    // Quantity hull helper — required by the quantity-array predicate at query time,
    // so create it unconditionally (not only when a quantity param is indexed).
    if let Err(e) = sqlx_core::raw_sql::raw_sql(AssertSqlSafe(FHIR_QTY_HULL_RANGE_DDL.to_string()))
        .execute(pool)
        .await
    {
        warn!(error = %e, "failed to create quantity hull helper");
    }
    // Array hull helper — backs the eq/ap GiST index and the eq/ap query predicate, so
    // create it unconditionally (a query may target a non-indexed quantity param).
    if let Err(e) =
        sqlx_core::raw_sql::raw_sql(AssertSqlSafe(FHIR_QTY_HULL_RANGE_ARR_DDL.to_string()))
            .execute(pool)
            .await
    {
        warn!(error = %e, "failed to create quantity array-hull helper");
    }
    // Value-floor buckets — the eq/ap predicate of multi-valued quantity params.
    if let Err(e) =
        sqlx_core::raw_sql::raw_sql(AssertSqlSafe(FHIR_QTY_FLOOR_BUCKETS_DDL.to_string()))
            .execute(pool)
            .await
    {
        warn!(error = %e, "failed to create quantity floor-bucket helper");
    }
    // Canonical UCUM hull — used by the UCUM arm of every quantity predicate.
    if let Err(e) = sqlx_core::raw_sql::raw_sql(AssertSqlSafe(FHIR_UCUM_HULL_DDL.to_string()))
        .execute(pool)
        .await
    {
        warn!(error = %e, "failed to create canonical UCUM hull helper");
    }
    // Quantity union min/max extractors — back the single-btree quantity predicate and
    // its functional indexes; used at query time even for non-indexed quantity params.
    for ddl in [FHIR_QTY_EXTRACT_MAX_DDL, FHIR_QTY_EXTRACT_MIN_DDL] {
        if let Err(e) = sqlx_core::raw_sql::raw_sql(AssertSqlSafe(ddl.to_string()))
            .execute(pool)
            .await
        {
            warn!(error = %e, "failed to create quantity extract helper");
        }
    }
    // Reference canonicalization helpers — used by BOTH the reference functional index
    // and the query predicate, so create them unconditionally (a query may target a
    // non-indexed reference param and still call fhir_extract_ref). fhir_norm_ref must
    // exist before fhir_extract_ref references it.
    if let Err(e) = sqlx_core::raw_sql::raw_sql(AssertSqlSafe(FHIR_NORM_REF_DDL.to_string()))
        .execute(pool)
        .await
    {
        warn!(error = %e, "failed to create fhir_norm_ref helper");
    }
    if let Err(e) = sqlx_core::raw_sql::raw_sql(AssertSqlSafe(FHIR_EXTRACT_REF_DDL.to_string()))
        .execute(pool)
        .await
    {
        warn!(error = %e, "failed to create fhir_extract_ref helper");
    }

    let mut created = 0usize;
    let mut registry_updates = Vec::new();
    // Dedup identical index bodies across params. Overlapping params build the same
    // functional index on the same expression (e.g. value-quantity, combo-value-quantity
    // and component-value-quantity all derive a `valueQuantity.value` btree and a shared
    // `component[*].valueQuantity.value` hull). The planner matches by EXPRESSION not name,
    // so one physical index serves all of them — building the duplicates only taxes writes.
    // Key = the `ON "table" ...` tail (everything after the index name).
    let mut seen_bodies: std::collections::HashSet<String> = std::collections::HashSet::new();
    let index_body =
        |ddl: &str| -> Option<String> { ddl.rfind(" ON ").map(|i| ddl[i..].to_string()) };
    for spec in params {
        let Some((resource_type, code)) = spec.split_once('.') else {
            warn!(
                spec,
                "ignoring malformed indexed_params entry (want ResourceType.code)"
            );
            continue;
        };
        let Some(param) = registry.get(resource_type, code) else {
            continue;
        };
        let Some(expression) = param.expression.as_deref() else {
            continue;
        };
        let segments = fhirpath_to_jsonb_path(expression, resource_type);
        let table = resource_type.to_lowercase();

        // Replacing an immutable function would leave old GIN keys in place.
        // Use a separate namespace for component-based Address extractors and indexes.
        let string_table = if param.element_type_hint.is_address() {
            format!("v2_{table}")
        } else {
            table.clone()
        };
        // STRING params get the typed-extraction fast path (built ahead of the DDL
        // match so we can record the function name on the registry on success).
        if param.param_type == SearchParameterType::String {
            let annotated = build_annotated_paths_for_param(&param, resource_type, resolver).await;
            if let Some((fn_name, fn_ddl, _)) =
                build_typed_extract_fn(&string_table, code, &annotated)
            {
                match sqlx_core::raw_sql::raw_sql(AssertSqlSafe(fn_ddl.to_string()))
                    .execute(pool)
                    .await
                {
                    Ok(_) => {
                        let index_ddl = format!(
                            "CREATE INDEX IF NOT EXISTS \"idx_{string_table}_{code}_str\" ON \"{table}\" \
                             USING gin (fhir_text_blob({fn_name}(resource)) gin_trgm_ops)"
                        );
                        match sqlx_core::raw_sql::raw_sql(AssertSqlSafe(index_ddl.to_string()))
                            .execute(pool)
                            .await
                        {
                            Ok(_) => {
                                registry_updates
                                    .push((*param).clone().with_typed_extract_fn(fn_name));
                                created += 1;
                                debug!(
                                    resource_type,
                                    code, "created typed functional string index"
                                );
                                continue;
                            }
                            Err(e) => {
                                warn!(
                                    resource_type,
                                    code,
                                    error = %e,
                                    "skipped typed functional string index"
                                );
                                continue;
                            }
                        }
                    }
                    Err(e) => {
                        // Function creation failed: fall back to the generic index.
                        warn!(
                            resource_type,
                            code,
                            error = %e,
                            "typed extraction function failed; using generic string index"
                        );
                    }
                }
            }
        }

        let ddl = match param.param_type {
            SearchParameterType::Date => {
                // Cheap min/max hull GiST index — the indexable prefilter the in-place
                // date predicate ANDs with an exact per-occurrence multirange recheck.
                // The hull is far cheaper to maintain on write than the multirange and,
                // crucially, far cheaper to SCAN under load (a tstzrange GiST is smaller
                // and more selective than a tstzmultirange one); a multirange index was
                // measured slower end-to-end. Precompiled jsonpath[] (baked literals);
                // the predicate (types/date.rs) builds the identical expression so the
                // planner matches this functional GiST index.
                let lower_jpa = paths_to_jsonpath_array(&date_lower_paths(&segments));
                let upper_jpa = paths_to_jsonpath_array(&date_upper_paths(&segments));
                format!(
                    "CREATE INDEX IF NOT EXISTS \"idx_{table}_{code}_date\" ON \"{table}\" \
                     USING gist (tstzrange(\
                       fhir_extract_date_min(resource, {lower_jpa}), \
                       fhir_extract_date_max(resource, {upper_jpa}), '[]'))"
                )
            }
            SearchParameterType::String => {
                let paths_json =
                    paths_to_json(&extraction_paths(&segments, &param.element_type_hint));
                format!(
                    "CREATE INDEX IF NOT EXISTS \"idx_{string_table}_{code}_str\" ON \"{table}\" \
                     USING gin (fhir_text_blob(fhir_extract_text(resource, '{paths_json}'::jsonb)) gin_trgm_ops)"
                )
            }
            // Top-level code token params (e.g. Encounter.status, Patient.gender): a
            // btree on the text value. Unlike a bitmap over the document GIN it has
            // statistics and returns rows lazily, so a code most rows share stops
            // after `_count` matches. The registry flag switches the predicate
            // (types/token.rs) to the identical `resource->>'<code>'` expression.
            SearchParameterType::Token
                if matches!(&param.element_type_hint, ElementTypeHint::SimpleCode)
                    && segments.len() == 1 =>
            {
                let text = build_jsonb_accessor("resource", &segments, true);
                let ddl = format!(
                    "CREATE INDEX IF NOT EXISTS \"idx_{table}_{code}_code\" ON \"{table}\" (({text}))"
                );
                match sqlx_core::raw_sql::raw_sql(AssertSqlSafe(ddl))
                    .execute(pool)
                    .await
                {
                    Ok(_) => {
                        registry_updates.push((*param).clone().with_scalar_code_index());
                        created += 1;
                        debug!(resource_type, code, "created code functional index");
                    }
                    Err(e) => {
                        warn!(resource_type, code, error = %e, "skipped code functional index");
                    }
                }
                continue;
            }
            // CodeableConcept/Coding token params — repeating (e.g. Observation.category,
            // predicate `<subtree> @> '[...]'`) or scalar (e.g. Encounter.class, predicate
            // `<subtree> @> '{...}'`). A dedicated GIN on just that subtree is small and
            // selective, so the planner uses it — the whole-resource GIN is estimated too
            // non-selective and gets skipped for a Seq Scan under LIMIT (catastrophic at scale).
            SearchParameterType::Token
                if matches!(&param.element_type_hint, ElementTypeHint::Token)
                    || matches!(
                        &param.element_type_hint,
                        ElementTypeHint::Array(t) if t == "CodeableConcept" || t == "Coding"
                    ) =>
            {
                let subtree = build_jsonb_accessor("resource", &segments, false);
                format!(
                    "CREATE INDEX IF NOT EXISTS \"idx_{table}_{code}_token\" ON \"{table}\" \
                     USING gin (({subtree}) jsonb_path_ops)"
                )
            }
            // Reference params (e.g. Observation.subject/encounter/performer). The
            // in-place predicate (types/mod.rs) flattens <segments>.reference into a
            // text[] via fhir_extract_ref and matches with `&&`. A GIN over the
            // identical expression turns the per-row jsonb_array_elements seq scan
            // into a Bitmap Index Scan. Lax jsonpath `[*]` handles single-object and
            // array references uniformly. fhir_extract_ref canonicalizes each ref
            // (version-stripped, base-free), matching the predicate's candidate forms.
            SearchParameterType::Reference => {
                let mut ref_segs = segments.clone();
                ref_segs.push("reference".to_string());
                let jpa = paths_to_jsonpath_array(&[ref_segs]);
                format!(
                    "CREATE INDEX IF NOT EXISTS \"idx_{table}_{code}_ref\" ON \"{table}\" \
                     USING gin (fhir_extract_ref(resource, {jpa}))"
                )
            }
            // Quantity params (e.g. Observation.value-quantity, combo/component-*). A
            // `combo-*` quantity binds a union of co-located paths (top-level
            // `valueQuantity` AND `component[*].valueQuantity`); one index covers them.
            SearchParameterType::Quantity => {
                let mut all_paths = param
                    .expression
                    .as_deref()
                    .map(|e| {
                        octofhir_search::sql_builder::fhirpath_to_jsonb_paths(e, resource_type)
                    })
                    .filter(|p| !p.is_empty())
                    .unwrap_or_else(|| vec![segments.clone()]);
                // Match the predicate (types/mod.rs): no index for dead
                // `value.ofType(SampledData)` branches (no `.value` scalar).
                all_paths.retain(|p| !p.last().is_some_and(|s| s.ends_with("SampledData")));
                if all_paths.is_empty() {
                    continue;
                }
                // One GiST over the `[min, max]` hull of the value union, matching
                // `render_quantity_union_clauses_as_or`'s `hull && numrange(...)` for
                // every prefix. The array literal is built by the SAME helper the
                // predicate uses, so the expressions are textually identical and the
                // planner uses the index.
                let arr = octofhir_search::sql_builder::quantity_value_jsonpath_array(&all_paths);
                let mut ddls = vec![format!(
                    "CREATE INDEX IF NOT EXISTS \"idx_{table}_{code}_qhull\" ON \"{table}\" \
                     USING gist ((fhir_qty_hull_range_arr(resource, {arr})))"
                )];
                // Several values per resource: eq/ap probe the value floors instead,
                // since the hull of straddling values matches most rows.
                if quantity_paths_multi_valued(&all_paths) {
                    ddls.push(format!(
                        "CREATE INDEX IF NOT EXISTS \"idx_{table}_{code}_qbucket\" ON \"{table}\" \
                         USING gin ((fhir_qty_floor_buckets(resource, {arr})))"
                    ));
                }
                for ddl in ddls {
                    if let Some(body) = index_body(&ddl)
                        && !seen_bodies.insert(body)
                    {
                        debug!(resource_type, code, "skipped duplicate quantity index");
                        continue;
                    }
                    match sqlx_core::raw_sql::raw_sql(AssertSqlSafe(ddl))
                        .execute(pool)
                        .await
                    {
                        Ok(_) => {
                            created += 1;
                            debug!(resource_type, code, "created quantity functional index");
                        }
                        Err(e) => {
                            warn!(resource_type, code, error = %e, "skipped quantity functional index");
                        }
                    }
                }
                continue;
            }
            // Other token predicates are not yet index-matched in-place; their indexes
            // are added with those predicate rewrites.
            _ => continue,
        };

        if let Some(body) = index_body(&ddl)
            && !seen_bodies.insert(body)
        {
            debug!(resource_type, code, "skipped duplicate functional index");
            continue;
        }
        match sqlx_core::raw_sql::raw_sql(AssertSqlSafe(ddl.to_string()))
            .execute(pool)
            .await
        {
            Ok(_) => {
                created += 1;
                debug!(resource_type, code, "created functional search index");
            }
            Err(e) => {
                // Missing table (resource type not bootstrapped) or transient error.
                warn!(resource_type, code, error = %e, "skipped functional search index");
            }
        }
    }
    info!(created, "functional search indexes ensured");
    registry.register_all(registry_updates);
    created
}

/// One targeted partial composite index request (the db-side mirror of the server's
/// `CompositeIndexSpec`, kept here so this crate need not depend on the server crate).
#[derive(Debug, Clone)]
pub struct CompositePartialIndex {
    pub resource_type: String,
    pub param: String,
    pub system: Option<String>,
    pub code: String,
}

/// Create GiST indexes over the canonical UCUM hull for the given quantity
/// parameters (each `"ResourceType.code"`), serving the UCUM arm of their
/// search predicate. Opt-in: unit-aware matching works without them, but then
/// a search naming the UCUM system scans the table, while every write to an
/// indexed type pays for the index. Partial, so rows without UCUM quantities
/// stay out. Idempotent; unknown or non-quantity parameters are skipped.
pub async fn create_ucum_indexes(
    pool: &PgPool,
    registry: &SearchParameterRegistry,
    params: &[String],
) -> usize {
    let mut created = 0usize;
    for spec in params {
        let Some((resource_type, code)) = spec.split_once('.') else {
            warn!(spec, "skipped UCUM index: expected \"ResourceType.code\"");
            continue;
        };
        let Some(param) = registry.get(resource_type, code) else {
            warn!(spec, "skipped UCUM index: unknown search parameter");
            continue;
        };
        if param.param_type != SearchParameterType::Quantity {
            warn!(spec, "skipped UCUM index: not a quantity parameter");
            continue;
        }
        // Same paths as the quantity predicate (types/mod.rs), so the index
        // expression matches the one the search renders.
        let mut paths = param
            .expression
            .as_deref()
            .map(|e| octofhir_search::sql_builder::fhirpath_to_jsonb_paths(e, resource_type))
            .unwrap_or_default();
        paths.retain(|p| !p.last().is_some_and(|s| s.ends_with("SampledData")));
        if paths.is_empty() {
            continue;
        }
        let table = resource_type.to_lowercase();
        let ddl = format!(
            "CREATE INDEX IF NOT EXISTS \"idx_{table}_{code}_qucum\" ON \"{table}\" \
             USING gist (({})) WHERE ucum IS NOT NULL",
            octofhir_search::sql_builder::ucum_hull_expr("ucum", &paths)
        );
        match sqlx_core::raw_sql::raw_sql(AssertSqlSafe(ddl))
            .execute(pool)
            .await
        {
            Ok(_) => created += 1,
            Err(e) => warn!(spec, error = %e, "skipped UCUM index"),
        }
    }
    if created > 0 {
        info!(created, "created canonical UCUM indexes");
    }
    created
}

/// Create targeted PARTIAL composite indexes: a small GiST over the value hull of
/// a token+quantity composite, restricted (`WHERE`) to rows whose token component
/// equals a pinned code. The `WHERE` mirrors the INLINED `@>` containment the
/// composite render emits, so the planner uses the partial index for that exact
/// token instead of BitmapAnd-ing two large bitmaps; the hull serves every
/// comparison prefix. Indexes are pinned to the bare code: a system-qualified
/// search adds the bare containment it implies, so specs that differ only in
/// system share one index. Idempotent (`IF NOT EXISTS`).
pub async fn create_composite_partial_indexes(
    pool: &PgPool,
    registry: &SearchParameterRegistry,
    specs: &[CompositePartialIndex],
) -> usize {
    let mut created = 0usize;
    let mut seen = std::collections::HashSet::new();
    for spec in specs {
        if !seen.insert((&spec.resource_type, &spec.param, &spec.code)) {
            debug!(param = %spec.param, code = %spec.code, "composite partial: shares the bare-code index");
            continue;
        }
        let Some(param_def) = registry.get(&spec.resource_type, &spec.param) else {
            warn!(rt = %spec.resource_type, param = %spec.param, "composite partial: unknown param");
            continue;
        };
        let components = match octofhir_search::ir::resolve_composite_component_specs(
            registry,
            &spec.resource_type,
            &param_def,
        ) {
            Ok(c) => c,
            Err(e) => {
                warn!(param = %spec.param, error = %e, "composite partial: component resolve failed");
                continue;
            }
        };
        let (Some(token), Some(quant)) = (
            components
                .iter()
                .find(|c| c.search_type == SearchParameterType::Token),
            components
                .iter()
                .find(|c| c.search_type == SearchParameterType::Quantity),
        ) else {
            warn!(param = %spec.param, "composite partial: needs one token + one quantity component");
            continue;
        };
        // Value union (top-level AND component[*]). Drop SampledData (no scalar).
        let quant_paths: Vec<Vec<String>> =
            fhirpath_to_jsonb_paths(&quant.expression, &spec.resource_type)
                .into_iter()
                .filter(|p| !p.last().is_some_and(|s| s.ends_with("SampledData")))
                .collect();
        // WHERE = the SAME code containment the render emits (shared helper) so the
        // query predicate implies the partial-index predicate byte-for-byte.
        let token_paths = {
            let p = fhirpath_to_jsonb_paths(&token.expression, &spec.resource_type);
            if p.is_empty() {
                vec![fhirpath_to_jsonb_path(
                    &token.expression,
                    &spec.resource_type,
                )]
            } else {
                p
            }
        };
        // Only the values beside the pinned code — exactly the array the composite
        // render's hull predicate builds.
        let Some(arr) = composite_code_value_jsonpath_array(&quant_paths, &token_paths, &spec.code)
        else {
            warn!(param = %spec.param, "composite partial: no location pairs the code with a value — skipped");
            continue;
        };
        let where_clause =
            composite_token_containment_sql("resource", &token_paths, None, &spec.code);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        // The indexed expression and predicate are part of the name, so a changed
        // one builds a new index instead of `IF NOT EXISTS` keeping the stale one.
        (
            &spec.resource_type,
            &spec.param,
            &spec.code,
            &arr,
            &where_clause,
        )
            .hash(&mut hasher);
        let hash = hasher.finish();
        let table = spec.resource_type.to_lowercase();
        let pname: String = spec
            .param
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        // One partial GiST on the code's value hull — matching the render's
        // `fhir_qty_hull_range_arr(resource, <arr>) && numrange(...)`.
        let ddl = format!(
            "CREATE INDEX IF NOT EXISTS \"idx_{table}_{pname}_pthull_{hash:016x}\" ON \"{table}\" \
             USING gist ((fhir_qty_hull_range_arr(resource, {arr}))) WHERE {where_clause}"
        );
        match sqlx_core::raw_sql::raw_sql(AssertSqlSafe(ddl))
            .execute(pool)
            .await
        {
            Ok(_) => {
                created += 1;
                debug!(param = %spec.param, code = %spec.code, "created composite partial index");
            }
            Err(e) => {
                warn!(param = %spec.param, code = %spec.code, error = %e, "skipped composite partial index");
            }
        }
    }
    if !specs.is_empty() {
        info!(created, "composite partial indexes ensured");
    }
    created
}

/// Annotate each generic extraction path with per-segment array cardinality by
/// resolving every prefix (`path[..=i]`) against the element-type resolver. Segments
/// that don't resolve fall back to scalar (`false`).
async fn annotate_path(
    path: &[String],
    resource_type: &str,
    resolver: &dyn ElementTypeResolver,
) -> AnnotatedPath {
    let mut out = AnnotatedPath::with_capacity(path.len());
    for i in 0..path.len() {
        let prefix = path[..=i].join(".");
        let is_array = resolver
            .resolve(resource_type, &prefix)
            .await
            .map(|(_, is_array)| is_array)
            .unwrap_or(false);
        out.push((path[i].clone(), is_array));
    }
    out
}

/// Build the annotated extraction paths for a STRING param: the same generic paths
/// (`extraction_paths` over the FHIRPath-derived segments), each annotated with
/// per-segment array cardinality.
async fn build_annotated_paths_for_param(
    param: &octofhir_search::parameters::SearchParameter,
    resource_type: &str,
    resolver: &dyn ElementTypeResolver,
) -> Vec<AnnotatedPath> {
    let Some(expression) = param.expression.as_deref() else {
        return Vec::new();
    };
    let segments = fhirpath_to_jsonb_path(expression, resource_type);
    let paths = extraction_paths(&segments, &param.element_type_hint);
    let mut annotated = Vec::with_capacity(paths.len());
    for path in &paths {
        annotated.push(annotate_path(path, resource_type, resolver).await);
    }
    annotated
}
