//! Read two isolated profile catalogs from one PostgreSQL snapshot.
//! No registry, package priority, or process-wide schema cache participates.

use std::collections::{BTreeMap, VecDeque};

use fhir_diff::{Definition, Loaded, Package, package::base_dependencies};
use octofhir_api::ApiError;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx_core::{query::query, row::Row};
use sqlx_postgres::{PgConnection, PgPool};

const MAX_PACKAGES: usize = 128;
const MAX_DEFINITIONS: i64 = 10_000;
const MAX_BYTES: i64 = 64 * 1024 * 1024;
const MAX_MANIFEST_BYTES: i32 = 64 * 1024;

type Pins = BTreeMap<String, String>;

fn exact(name: &str, version: &str) -> bool {
    let valid_suffix = |s: &str| {
        s.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    };
    let (base, build) = version
        .split_once('+')
        .map_or((version, None), |(v, b)| (v, Some(b)));
    let (numeric, prerelease) = base
        .split_once('-')
        .map_or((base, None), |(v, p)| (v, Some(p)));
    name.len() <= 255
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && version.len() <= 128
        && numeric
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        && prerelease.is_none_or(valid_suffix)
        && build.is_none_or(valid_suffix)
}

pub(super) fn split_id(spec: &str) -> Result<(&str, &str), ApiError> {
    spec.split_once('@')
        .filter(|(name, version)| exact(name, version))
        .ok_or_else(|| ApiError::bad_request("Expected an exact installed package name@version"))
}

fn database(error: sqlx_core::Error) -> ApiError {
    tracing::error!(%error, "Failed to load installed package graph");
    ApiError::Internal("Could not read installed packages".into())
}

pub(super) async fn load(
    pool: &PgPool,
    old: &str,
    new: &str,
) -> Result<(Loaded, Loaded, String), ApiError> {
    let old = split_id(old)?;
    let new = split_id(new)?;
    let mut tx = pool.begin().await.map_err(database)?;
    query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(database)?;
    let before = side(&mut tx, old).await?;
    let after = side(&mut tx, new).await?;
    tx.commit().await.map_err(database)?;
    // Release the database snapshot before hashing potentially large guides.
    tokio::task::spawn_blocking(move || {
        let digest = fingerprint(&before, &after)?;
        Ok((before, after, digest))
    })
    .await
    .map_err(|_| ApiError::Internal("Package fingerprint worker failed".into()))?
}

// The storage manifest hash alone does not identify a package's content.
// Include each side in order, its selected roots and dependencies, all pins
// (including core), and the complete JSONB definitions used for validation.
fn fingerprint(before: &Loaded, after: &Loaded) -> Result<String, ApiError> {
    let mut hash = Sha256::new();
    hash.update(b"octofhir.package-impact.v1");
    let invalid = |_| ApiError::Internal("Cannot fingerprint installed profiles".into());
    for side in [before, after] {
        hash.update((side.dependencies.len() as u64).to_be_bytes());
        for pkg in std::iter::once(&side.package).chain(&side.dependencies) {
            let header = (
                &pkg.name,
                &pkg.version,
                &pkg.fhir_versions,
                &pkg.dependencies,
            );
            let metadata = serde_json::to_vec(&header).map_err(invalid)?;
            hash.update((metadata.len() as u64).to_be_bytes());
            hash.update(metadata);
            // Row IDs change on reinstall. Preserve duplicates, ignoring
            // insertion order, while retaining array order inside each SD.
            let mut digests = Vec::with_capacity(pkg.definitions.len());
            for definition in &pkg.definitions {
                let content = serde_json::to_vec(&definition.json).map_err(invalid)?;
                digests.push(Sha256::digest(content));
            }
            digests.sort_unstable();
            hash.update((digests.len() as u64).to_be_bytes());
            for digest in digests {
                hash.update(digest);
            }
        }
    }
    Ok(hex::encode(hash.finalize()))
}

#[derive(Default)]
struct Graph {
    selected: Pins,
    pending: VecDeque<(String, String)>,
    definitions: i64,
    bytes: i64,
}

impl Graph {
    fn enqueue(&mut self, root: &Package, source: &Package) -> Result<(), ApiError> {
        for (name, version) in base_dependencies(source) {
            // Official example bundles duplicate core definitions.
            if name.starts_with("hl7.fhir.r") && name.ends_with(".examples") {
                continue;
            }
            if !exact(name, version) {
                return Err(ApiError::Conflict(format!(
                    "{} has an unpinned profile dependency",
                    source.id()
                )));
            }
            // Match Impact::pinned. US Core can require a newer extensions
            // package directly than its SDC dependency references.
            let pin = root.dependencies.get(name).map_or(version, String::as_str);
            if let Some(previous) = self.selected.get(name) {
                if previous != pin {
                    return Err(ApiError::Conflict(format!(
                        "Conflicting dependency versions for {name} in {}",
                        root.id()
                    )));
                }
                continue;
            }
            if self.selected.len() >= MAX_PACKAGES {
                return Err(ApiError::bad_request(
                    "Too many installed profile dependencies",
                ));
            }
            self.selected.insert(name.into(), pin.into());
            self.pending.push_back((name.into(), pin.into()));
        }
        Ok(())
    }

    fn reserve(&mut self, count: i64, size: i64) -> Result<(), ApiError> {
        if !(0..=MAX_DEFINITIONS - self.definitions).contains(&count)
            || !(0..=MAX_BYTES - self.bytes).contains(&size)
        {
            return Err(ApiError::bad_request(
                "Installed profile graph exceeds the impact size limit",
            ));
        }
        self.definitions += count;
        self.bytes += size;
        Ok(())
    }
}

async fn side(conn: &mut PgConnection, (name, version): (&str, &str)) -> Result<Loaded, ApiError> {
    let mut graph = Graph::default();
    graph.selected.insert(name.into(), version.into());
    let package = read(conn, &mut graph, name, version).await?;
    graph.enqueue(&package, &package)?;
    let mut dependencies = Vec::new();
    while let Some((name, version)) = graph.pending.pop_front() {
        let dep = read(conn, &mut graph, &name, &version).await?;
        graph.enqueue(&package, &dep)?;
        dependencies.push(dep);
    }
    // Match the installed CLI catalog order.
    dependencies.reverse();
    Ok(Loaded {
        package,
        dependencies,
    })
}

fn manifest(
    pins: Option<Value>,
    embedded: bool,
    name: &str,
    version: &str,
) -> Result<Pins, ApiError> {
    // Archive uploads share the embedded writer. It may leave previous
    // pins on an overwritten package. Core dependencies are built in and
    // never reach this path (see base_dependencies).
    if embedded {
        return Err(ApiError::Conflict(format!(
            "Cannot verify the uploaded manifest for {name}@{version}. Install it through the package manager."
        )));
    }
    // Legacy NULL cannot establish that the dependency set was empty.
    let pins = pins.ok_or_else(|| {
        ApiError::Conflict(format!(
            "Missing or oversized dependency manifest for {name}@{version}. Reinstall this package."
        ))
    })?;
    serde_json::from_value(pins).map_err(|_| {
        ApiError::Conflict(format!("Invalid dependency manifest for {name}@{version}"))
    })
}

async fn read(
    conn: &mut PgConnection,
    graph: &mut Graph,
    name: &str,
    version: &str,
) -> Result<Package, ApiError> {
    // Bound the JSON before transferring or decoding definitions. Counting
    // serialized JSON also accounts for compressed PostgreSQL TOAST values.
    let row = query(
        "SELECT p.fhir_version, p.manifest_hash LIKE 'embedded:%' AS embedded,
                CASE WHEN octet_length(p.manifest_dependencies::text) <= $3
                     THEN p.manifest_dependencies END AS pins,
                s.n, s.bytes
           FROM fcm.packages p
          CROSS JOIN LATERAL (
              SELECT count(*) AS n, coalesce(sum(octet_length(content::text)), 0) AS bytes
                FROM fcm.resources
               WHERE package_name = p.name AND package_version = p.version
                 AND resource_type = 'StructureDefinition'
          ) s
          WHERE p.name = $1 AND p.version = $2",
    )
    .bind(name)
    .bind(version)
    .bind(MAX_MANIFEST_BYTES)
    .fetch_optional(&mut *conn)
    .await
    .map_err(database)?
    .ok_or_else(|| ApiError::NotFound(format!("Package {name}@{version} is not installed")))?;
    let dependencies = manifest(
        row.try_get("pins").map_err(database)?,
        row.try_get("embedded").map_err(database)?,
        name,
        version,
    )?;
    let release: Option<String> = row.try_get("fhir_version").map_err(database)?;
    graph.reserve(
        row.try_get("n").map_err(database)?,
        row.try_get("bytes").map_err(database)?,
    )?;
    let rows = query(
        "SELECT content FROM fcm.resources
          WHERE package_name = $1 AND package_version = $2
            AND resource_type = 'StructureDefinition'
          ORDER BY url, version, resource_id, id",
    )
    .bind(name)
    .bind(version)
    .fetch_all(&mut *conn)
    .await
    .map_err(database)?;
    let mut definitions = Vec::with_capacity(rows.len());
    for row in rows {
        let json: Value = row.try_get("content").map_err(database)?;
        let id = json["id"].as_str().unwrap_or_default();
        definitions.push(Definition {
            file: format!("StructureDefinition-{id}.json"),
            json,
        });
    }
    Ok(Package {
        name: name.into(),
        version: version.into(),
        fhir_versions: release.into_iter().collect(),
        dependencies,
        definitions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn guide(pins: &[(&str, &str)]) -> Package {
        Package {
            name: "guide".into(),
            version: "1".into(),
            dependencies: pins.iter().map(|&(n, v)| (n.into(), v.into())).collect(),
            ..Package::default()
        }
    }

    #[test]
    fn fingerprint_detects_replaced_content_and_pins_across_both_graphs() {
        let mut base = guide(&[("hl7.fhir.r4.core", "4.0.1")]);
        base.name = "base".into();
        for id in ["a", "b"] {
            base.definitions.push(Definition {
                file: format!("{id}.json"),
                json: json!({"id":id, "differential":{"element":[{"min":0}]}}),
            });
        }
        let old = Loaded {
            package: guide(&[("base", "1")]),
            dependencies: vec![base],
        };
        let mut new = old.clone();
        new.package.version = "2".into();
        let expected = fingerprint(&old, &new).unwrap();
        assert_eq!(expected.len(), 64);
        assert_ne!(expected, fingerprint(&new, &old).unwrap());
        new.dependencies[0].definitions.reverse();
        assert_eq!(expected, fingerprint(&old, &new).unwrap());

        let mut replaced = new.clone();
        replaced.dependencies[0].definitions[0].json["differential"]["element"][0]["min"] =
            json!(1);
        assert_ne!(expected, fingerprint(&old, &replaced).unwrap());
        let mut repinned = old.clone();
        repinned.dependencies[0]
            .dependencies
            .insert("hl7.fhir.r4.core".into(), "4.0.0".into());
        assert_ne!(expected, fingerprint(&repinned, &new).unwrap());
        new.package.fhir_versions.push("5.0.0".into());
        assert_ne!(expected, fingerprint(&old, &new).unwrap());
    }

    #[test]
    fn requires_explicit_installed_versions() {
        for version in ["1", "4.0.1", "5.3.0-ballot-tc1", "1.0.0-alpha.1+build.3"] {
            let id = format!("hl7.fhir.us.core@{version}");
            assert_eq!(split_id(&id).unwrap(), ("hl7.fhir.us.core", version));
        }
        for id in [
            "ig",
            "@1",
            "ig@",
            "ig@latest",
            "ig@current",
            "ig@1.x",
            "ig@2.*",
            "ig@^3.0.0",
            "ig@1 || 2",
            "ig@1@2",
            "ig@1.0-",
            "ig@1+2+3",
            "ig @1",
            "../ig@1",
        ] {
            assert!(split_id(id).is_err(), "{id}");
        }
    }

    #[test]
    fn unknown_dependencies_are_not_an_empty_manifest() {
        assert!(manifest(Some(json!({"stale":"1"})), true, "ig", "1").is_err());
        assert!(manifest(None, false, "ig", "1").is_err());
        assert!(manifest(Some(json!({"other":null})), false, "ig", "1").is_err());
        assert!(
            manifest(Some(json!({})), false, "ig", "1")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn each_side_uses_its_own_explicit_pin_once() {
        for version in ["1", "2"] {
            let root = guide(&[
                ("extensions", version),
                ("hl7.fhir.r4.core", "4.0.1"),
                ("hl7.terminology.r4", "5.0.0"),
                ("hl7.fhir.r4.examples", "4.0.1"),
            ]);
            let mut graph = Graph::default();
            graph
                .selected
                .insert(root.name.clone(), root.version.clone());
            graph.enqueue(&root, &root).unwrap();
            graph
                .enqueue(&root, &guide(&[("extensions", "3"), ("guide", "1")]))
                .unwrap();
            assert_eq!(
                graph.pending.pop_front(),
                Some(("extensions".into(), version.into()))
            );
            assert!(graph.pending.is_empty());
        }
    }

    #[test]
    fn unresolved_version_choices_fail_closed() {
        let root = guide(&[]);
        let mut graph = Graph::default();
        graph.enqueue(&root, &guide(&[("shared", "1")])).unwrap();
        assert!(graph.enqueue(&root, &guide(&[("shared", "2")])).is_err());
        assert!(
            graph
                .enqueue(&root, &guide(&[("other", "latest")]))
                .is_err()
        );
    }

    #[test]
    fn limits_apply_across_the_graph_before_fetching_content() {
        let mut graph = Graph::default();
        graph.reserve(1, 1).unwrap();
        graph.reserve(MAX_DEFINITIONS - 1, MAX_BYTES - 1).unwrap();
        assert!(graph.reserve(1, 0).is_err());
        assert!(graph.reserve(0, i64::MAX).is_err());
        let root = guide(&[]);
        for n in 0..MAX_PACKAGES {
            graph.selected.insert(format!("dep{n}"), "1".into());
        }
        assert!(graph.enqueue(&root, &guide(&[("extra", "1")])).is_err());
        assert!(graph.pending.is_empty());
    }
}
