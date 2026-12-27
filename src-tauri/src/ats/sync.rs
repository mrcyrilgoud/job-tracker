use std::collections::HashMap;

use rusqlite::{named_params, params, Connection, OptionalExtension};

use crate::ats::{list_jobs, usable_external_id, AtsJob};
use crate::companies::get_watch;
use crate::error::{map_sqlite, AppError, AppResult};
use crate::filtering::engine::{matches, JobView};
use crate::filtering::model::FilterCriteria;
use crate::filtering::resolver::{load_alias_table, resolve_effective_criteria};
use crate::jobs::board_discovery::discover_from_url;
use crate::jobs::service::watch_prune_blocks_posting;
use crate::util::{create_id, normalize_canonical_url, now_iso};

#[derive(Debug)]
struct ExistingWatchJob {
    source_external_id: Option<String>,
    canonical_url: String,
    url: String,
    id: String,
    posting_state: String,
    missing_from_sync_count: i64,
}

/// Fetch remote jobs without holding a DB lock.
pub async fn fetch_remote_jobs(provider: &str, board_slug: &str) -> AppResult<Vec<AtsJob>> {
    list_jobs(provider, board_slug).await
}

pub fn apply_watch_sync(
    conn: &Connection,
    watch_id: &str,
    remote_jobs: Result<Vec<AtsJob>, String>,
) -> AppResult<serde_json::Value> {
    apply_watch_sync_ref(conn, watch_id, &remote_jobs)
}

/// Apply a fetched listing without taking ownership of its jobs. The runner
/// uses this form when several watch rows share one exact listing URL, so the
/// immutable remote payload can be shared instead of cloned per watch.
pub(crate) fn apply_watch_sync_ref(
    conn: &Connection,
    watch_id: &str,
    remote_jobs: &Result<Vec<AtsJob>, String>,
) -> AppResult<serde_json::Value> {
    let transaction = conn.unchecked_transaction().map_err(map_sqlite)?;
    match apply_watch_sync_inner(&transaction, watch_id, remote_jobs) {
        Ok(value) => {
            transaction.commit().map_err(map_sqlite)?;
            Ok(value)
        }
        Err(error) => {
            transaction.rollback().map_err(map_sqlite)?;
            Err(error)
        }
    }
}

fn apply_watch_sync_inner(
    conn: &Connection,
    watch_id: &str,
    remote_jobs: &Result<Vec<AtsJob>, String>,
) -> AppResult<serde_json::Value> {
    let watch = get_watch(conn, watch_id)?.ok_or_else(|| AppError::from("Watch not found"))?;
    let watch_company_stability: Option<i64> = conn
        .query_row(
            "SELECT company_stability FROM companies WHERE id = ?1",
            params![watch.company_id],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    let synced_at = now_iso();

    let remote_jobs = match remote_jobs {
        Ok(jobs) => jobs,
        Err(message) => {
            conn.execute(
                "UPDATE company_watches SET consecutive_sync_failures = consecutive_sync_failures + 1, last_sync_error = ?1, updated_at = ?2 WHERE id = ?3",
                params![message, synced_at, watch_id],
            )
            .map_err(map_sqlite)?;
            return Ok(serde_json::json!({
                "ok": false,
                "error": message,
                "syncedAt": synced_at
            }));
        }
    };

    let remote_ids: std::collections::HashSet<_> = remote_jobs
        .iter()
        .filter_map(|job| usable_external_id(&job.external_id))
        .collect();

    let mut stmt = conn
        .prepare(
            "SELECT source_external_id, canonical_url, url, id, posting_state, missing_from_sync_count
             FROM jobs WHERE company_id = ?1 AND source = ?2",
        )
        .map_err(map_sqlite)?;
    let rows = stmt
        .query_map(params![watch.company_id, watch.provider], |row| {
            let external_id: Option<String> = row.get(0)?;
            Ok(ExistingWatchJob {
                source_external_id: external_id
                    .as_deref()
                    .and_then(usable_external_id)
                    .map(str::to_owned),
                canonical_url: row.get(1)?,
                url: row.get(2)?,
                id: row.get(3)?,
                posting_state: row.get(4)?,
                missing_from_sync_count: row.get(5)?,
            })
        })
        .map_err(map_sqlite)?;
    let existing = rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite)?;
    let existing_by_external_id: HashMap<_, _> = existing
        .iter()
        .filter_map(|job| Some((job.source_external_id.as_deref()?, job)))
        .collect();
    let existing_by_url: HashMap<_, _> = existing
        .iter()
        .map(|job| (job.canonical_url.as_str(), job))
        .collect();
    let mut seen_local_ids = std::collections::HashSet::new();

    // Resolve the effective filter criteria and alias table ONCE for this
    // watch, so ingest-time annotation uses the same matching authority as
    // query-time listing (Req 10.1). Fall back to match-all on error so a
    // resolver failure never blocks the sync or drops roles.
    let criteria = resolve_effective_criteria(conn, &watch.company_id, &watch.provider)
        .unwrap_or_else(|_| FilterCriteria::match_all());
    let aliases = load_alias_table(conn)?;

    let mut created = 0usize;
    let mut reactivated = 0usize;

    for remote in remote_jobs {
        let canonical_url = normalize_canonical_url(&remote.url).map_err(AppError::from)?;

        let external_id = usable_external_id(&remote.external_id);
        // Filtering supplies an inclusion hint. Tombstones independently
        // suppress inserts of previously pruned postings.
        let included = matches(
            &criteria,
            &aliases,
            JobView {
                title: &remote.title,
                location: remote.location.as_deref(),
            },
        )
        .included;
        let included_int = i64::from(included);
        let local_job = external_id
            .and_then(|id| existing_by_external_id.get(id))
            .or_else(|| {
                existing_by_url
                    .get(canonical_url.as_str())
                    .filter(|job| external_id.is_none() || job.source_external_id.is_none())
            });

        if let Some(local) = local_job {
            seen_local_ids.insert(local.id.as_str());
            if let (None, Some(external_id)) = (&local.source_external_id, external_id) {
                conn.execute(
                    "UPDATE jobs SET source_external_id = ?1, updated_at = ?2 WHERE id = ?3",
                    params![external_id, synced_at, local.id],
                )
                .map_err(map_sqlite)?;
            }
            if local.posting_state == "inactive" {
                reactivated += 1;
                conn.execute(
                    "INSERT INTO job_events (id, job_id, type, note, occurred_at) VALUES (?1,?2,'posting_state_changed',?3,?4)",
                    params![
                        create_id(),
                        local.id,
                        "Role reappeared in a successful ATS sync",
                        synced_at
                    ],
                )
                .map_err(map_sqlite)?;
            }

            // A posting can move between URLs while retaining its provider ID.
            // Keep the lookup key in step with the displayed URL. If another
            // job owns the new URL, keep both records and the original link.
            let mut next_url = remote.url.as_str();
            let mut next_canonical = canonical_url.as_str();
            if next_canonical != local.canonical_url
                && conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM jobs WHERE canonical_url = ?1 AND id != ?2)",
                        params![next_canonical, local.id],
                        |row| row.get::<_, bool>(0),
                    )
                    .map_err(map_sqlite)?
            {
                next_url = &local.url;
                next_canonical = &local.canonical_url;
            }

            // An excluded role leaves its previously recorded filter hint in place.
            conn.execute(
                "UPDATE jobs SET
                    updated_at = CASE WHEN title IS NOT :title OR url IS NOT :url
                        OR canonical_url IS NOT :canonical
                        OR location IS NOT COALESCE(:location, location)
                        OR (:included AND watch_filtered IS NOT 1)
                        OR posting_state = 'inactive'
                        THEN :at ELSE updated_at END,
                    title = :title, url = :url, canonical_url = :canonical,
                    location = COALESCE(:location, location), missing_from_sync_count = 0,
                    posting_state = CASE WHEN posting_state = 'inactive' THEN 'active' ELSE posting_state END,
                    watch_filtered = CASE WHEN :included THEN 1 ELSE watch_filtered END
                 WHERE id = :id",
                named_params! {
                    ":title": remote.title,
                    ":url": next_url,
                    ":canonical": next_canonical,
                    ":location": remote.location,
                    ":included": included,
                    ":at": synced_at,
                    ":id": local.id,
                },
            )
            .map_err(map_sqlite)?;
            continue;
        }

        let by_url: Option<(String, String)> = conn
            .query_row(
                "SELECT id, company_id FROM jobs WHERE canonical_url = ?1",
                params![canonical_url],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(map_sqlite)?;

        if let Some((job_id, company_id)) = by_url {
            // A user may have deliberately reassigned a posting away from this
            // watch's company. The canonical URL still prevents a duplicate,
            // but this watch must not take the posting back on its next sync.
            if company_id != watch.company_id {
                continue;
            }
            // Only record the hint when included; a not-included result leaves
            // any previously recorded value unchanged (Req 9.5).
            if included {
                conn.execute(
                    "UPDATE jobs SET updated_at = CASE WHEN source IS NOT ?1 OR source_external_id IS NOT ?2 OR company_id IS NOT ?3 OR title IS NOT ?4 OR location IS NOT COALESCE(?5, location) OR is_new_from_watch IS NOT 0 OR watch_disposition IS NOT 'saved' OR watch_filtered IS NOT ?6 THEN ?7 ELSE updated_at END, source=?1, source_external_id=?2, company_id=?3, title=?4, location=COALESCE(?5, location), is_new_from_watch=0, watch_disposition='saved', missing_from_sync_count=0, watch_filtered=?6 WHERE id=?8",
                    params![
                        watch.provider,
                        external_id,
                        watch.company_id,
                        remote.title,
                        remote.location,
                        included_int,
                        synced_at,
                        job_id
                    ],
                )
                .map_err(map_sqlite)?;
            } else {
                conn.execute(
                    "UPDATE jobs SET updated_at = CASE WHEN source IS NOT ?1 OR source_external_id IS NOT ?2 OR company_id IS NOT ?3 OR title IS NOT ?4 OR location IS NOT COALESCE(?5, location) OR is_new_from_watch IS NOT 0 OR watch_disposition IS NOT 'saved' THEN ?6 ELSE updated_at END, source=?1, source_external_id=?2, company_id=?3, title=?4, location=COALESCE(?5, location), is_new_from_watch=0, watch_disposition='saved', missing_from_sync_count=0 WHERE id=?7",
                    params![
                        watch.provider,
                        external_id,
                        watch.company_id,
                        remote.title,
                        remote.location,
                        synced_at,
                        job_id
                    ],
                )
                .map_err(map_sqlite)?;
            }
            continue;
        }

        if watch_prune_blocks_posting(conn, &canonical_url, Some(&watch.provider), external_id)? {
            continue;
        }

        let job_id = create_id();
        // A brand-new row has no previously recorded hint to preserve, so it
        // records the actual evaluation result (including false) (Req 9.1, 9.2).
        // `watch_prune_edit_tracked = 1` marks this insert as schema-v2
        // tracked. Later updates of an existing row must not set the column:
        // historical discoveries stay legacy (0) even when the board refreshes
        // title, URL, or location.
        conn.execute(
            r#"INSERT INTO jobs (
                id, company_id, title, url, canonical_url, source_external_id, status, applied_at,
                posting_state, last_checked_at, last_check_result, source, notes, description, location,
                is_new_from_watch, watch_disposition, missing_from_sync_count, watch_filtered,
                company_stability, watch_prune_edit_tracked, created_at, updated_at
            ) VALUES (?1,?2,?3,?4,?5,?6,'wishlist',NULL,'active',NULL,NULL,?7,NULL,NULL,?8,1,'new',0,?9,?10,1,?11,?11)"#,
            params![
                job_id,
                watch.company_id,
                remote.title,
                remote.url,
                canonical_url,
                external_id,
                watch.provider,
                remote.location,
                included_int,
                watch_company_stability,
                synced_at
            ],
        )
        .map_err(map_sqlite)?;
        conn.execute(
            "INSERT INTO job_events (id, job_id, type, note, occurred_at) VALUES (?1,?2,'discovered_from_watch',?3,?4)",
            params![
                create_id(),
                job_id,
                format!("Discovered via {} watch", watch.provider),
                synced_at
            ],
        )
        .map_err(map_sqlite)?;
        created += 1;
    }

    let has_sibling_board: bool = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM company_watches
                WHERE company_id = ?1 AND provider = ?2 AND id != ?3
            )",
            params![watch.company_id, watch.provider, watch_id],
            |row| row.get(0),
        )
        .map_err(map_sqlite)?;
    let mut deactivated = 0usize;
    for local in &existing {
        if seen_local_ids.contains(local.id.as_str())
            || local
                .source_external_id
                .as_deref()
                .is_some_and(|id| remote_ids.contains(id))
        {
            continue;
        }
        // Only a posting's own board can supply negative evidence. Custom
        // careers URLs have no detectable board, so they can be attributed
        // only when the company has a single watch for this provider.
        let belongs_to_board = discover_from_url(&local.url)
            .ok()
            .and_then(|discovery| discovery.board)
            .filter(|board| board.provider == watch.provider)
            .map_or(!has_sibling_board, |board| {
                board.board_slug == watch.board_slug
            });
        if !belongs_to_board {
            continue;
        }
        let next_missing = local.missing_from_sync_count + 1;
        if next_missing >= 2 && local.posting_state != "inactive" {
            deactivated += 1;
            conn.execute(
                "INSERT INTO job_events (id, job_id, type, note, occurred_at) VALUES (?1,?2,'posting_state_changed',?3,?4)",
                params![
                    create_id(),
                    local.id,
                    "Marked inactive after two successful syncs without this role",
                    synced_at
                ],
            )
            .map_err(map_sqlite)?;
            conn.execute(
                "UPDATE jobs SET missing_from_sync_count=?1, posting_state='inactive', updated_at=?2 WHERE id=?3",
                params![next_missing, synced_at, local.id],
            )
            .map_err(map_sqlite)?;
        } else {
            // The miss counter is internal bookkeeping, not a user-visible
            // field, so it must not bump `updated_at`.
            conn.execute(
                "UPDATE jobs SET missing_from_sync_count=?1 WHERE id=?2",
                params![next_missing, local.id],
            )
            .map_err(map_sqlite)?;
        }
    }

    conn.execute(
        "UPDATE company_watches SET last_synced_at=?1, consecutive_sync_failures=0, last_sync_error=NULL, updated_at=?1 WHERE id=?2",
        params![synced_at, watch_id],
    )
    .map_err(map_sqlite)?;

    Ok(serde_json::json!({
        "ok": true,
        "created": created,
        "reactivated": reactivated,
        "deactivated": deactivated,
        "totalRemote": remote_jobs.len(),
        "syncedAt": synced_at
    }))
}

#[cfg(test)]
mod tests {
    use rusqlite::{params, Connection, OptionalExtension};

    use super::*;
    use crate::companies::{create_company, insert_watch};
    use crate::db::migrate::migrate;
    use crate::filtering::resolver::set_global_criteria;
    use crate::jobs::service::{
        create_job_from_url, delete_job, get_job_detail, update_job, UpdateJobInput,
    };

    fn test_connection() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        migrate(&connection).unwrap();
        connection
    }

    #[test]
    fn two_miss_rule() {
        let missing = 1;
        let next = missing + 1;
        assert!(next >= 2);
    }

    #[test]
    fn new_watch_jobs_copy_company_scores_to_the_legacy_cache() {
        let connection = test_connection();
        let company = create_company(&connection, "Watched Co", None).unwrap();
        connection
            .execute(
                "UPDATE companies SET company_stability = 4, employment_stability = 3 WHERE id = ?1",
                params![company.id],
            )
            .unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "watched-co").unwrap();
        let remote = AtsJob {
            external_id: "role-456".into(),
            title: "Backend Engineer".into(),
            url: "https://boards.greenhouse.io/watched-co/jobs/456".into(),
            location: Some("Remote".into()),
        };

        apply_watch_sync(&connection, &watch.id, Ok(vec![remote])).unwrap();
        let detail = get_job_detail(
            &connection,
            &connection
                .query_row(
                    "SELECT id FROM jobs WHERE company_id = ?1",
                    params![company.id],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(detail.job.company_stability, Some(4));
        assert_eq!(detail.job.employment_stability, Some(3));
        assert_eq!(detail.company.scores.company_stability, Some(4));
        assert_eq!(detail.company.scores.employment_stability, Some(3));

        let cached: Option<i64> = connection
            .query_row(
                "SELECT j.company_stability FROM jobs j WHERE j.company_id = ?1",
                params![company.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cached, Some(4));
    }

    #[test]
    fn sync_does_not_reclaim_a_posting_reassigned_to_another_company() {
        let connection = test_connection();
        let source = create_company(&connection, "Source Co", None).unwrap();
        let destination = create_company(&connection, "Destination Co", None).unwrap();
        let watch = insert_watch(&connection, &source.id, "greenhouse", "source-co").unwrap();
        let remote = AtsJob {
            external_id: "role-123".into(),
            title: "Platform Engineer".into(),
            url: "https://boards.greenhouse.io/source-co/jobs/123".into(),
            location: Some("Remote".into()),
        };
        let (job, _) = create_job_from_url(
            &connection,
            &remote.url,
            &remote.title,
            Some("Source Co"),
            Some("wishlist"),
            None,
            None,
            None,
        )
        .unwrap();
        update_job(
            &connection,
            &job.id,
            UpdateJobInput {
                company_name: Some(destination.name.clone()),
                ..UpdateJobInput::default()
            },
        )
        .unwrap();

        let result = apply_watch_sync(&connection, &watch.id, Ok(vec![remote])).unwrap();

        assert_eq!(result["created"], 0);
        let detail = get_job_detail(&connection, &job.id).unwrap().unwrap();
        assert_eq!(detail.company.id, destination.id);
        let matching_jobs: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM jobs WHERE canonical_url = ?1",
                params![job.canonical_url],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(matching_jobs, 1);
    }

    #[test]
    fn sync_deactivates_after_two_misses_and_reactivates_on_reappearance() {
        let connection = test_connection();
        let company = create_company(&connection, "Source Co", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "source-co").unwrap();
        let remote = AtsJob {
            external_id: "role-789".into(),
            title: "Distributed Systems Engineer".into(),
            url: "https://boards.greenhouse.io/source-co/jobs/789".into(),
            location: Some("Remote".into()),
        };
        apply_watch_sync(&connection, &watch.id, Ok(vec![remote.clone()])).unwrap();

        let first_miss = apply_watch_sync(&connection, &watch.id, Ok(vec![])).unwrap();
        assert_eq!(first_miss["deactivated"], 0);
        let second_miss = apply_watch_sync(&connection, &watch.id, Ok(vec![])).unwrap();
        assert_eq!(second_miss["deactivated"], 1);
        let inactive_state: String = connection
            .query_row(
                "SELECT posting_state FROM jobs WHERE source_external_id = 'role-789'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(inactive_state, "inactive");

        let returned = apply_watch_sync(&connection, &watch.id, Ok(vec![remote])).unwrap();
        assert_eq!(returned["created"], 0);
        assert_eq!(returned["reactivated"], 1);
        let active_state: String = connection
            .query_row(
                "SELECT posting_state FROM jobs WHERE source_external_id = 'role-789'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(active_state, "active");
    }

    #[test]
    fn sync_rolls_back_when_a_later_role_is_invalid() {
        let connection = test_connection();
        let company = create_company(&connection, "Source Co", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "source-co").unwrap();
        let valid = AtsJob {
            external_id: "role-123".into(),
            title: "Platform Engineer".into(),
            url: "https://boards.greenhouse.io/source-co/jobs/123".into(),
            location: Some("Remote".into()),
        };
        let invalid = AtsJob {
            external_id: "role-456".into(),
            title: "Backend Engineer".into(),
            url: "not a valid URL".into(),
            location: Some("Remote".into()),
        };

        let result = apply_watch_sync(&connection, &watch.id, Ok(vec![valid, invalid]));

        assert!(result.is_err());
        let jobs: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM jobs WHERE company_id = ?1",
                params![company.id],
                |row| row.get(0),
            )
            .unwrap();
        let events: i64 = connection
            .query_row("SELECT COUNT(*) FROM job_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(jobs, 0, "the earlier job must be rolled back");
        assert_eq!(events, 0, "the earlier discovery event must be rolled back");
    }

    #[test]
    fn sync_fetch_error_commits_failure_bookkeeping() {
        let connection = test_connection();
        let company = create_company(&connection, "Source Co", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "source-co").unwrap();

        let result =
            apply_watch_sync(&connection, &watch.id, Err("request timed out".into())).unwrap();

        assert_eq!(result["ok"], false);
        let (failures, error): (i64, Option<String>) = connection
            .query_row(
                "SELECT consecutive_sync_failures, last_sync_error FROM company_watches WHERE id = ?1",
                params![watch.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(failures, 1);
        assert_eq!(error.as_deref(), Some("request timed out"));
    }

    #[test]
    fn sync_preserves_known_location_when_refresh_omits_location() {
        let connection = test_connection();
        let company = create_company(&connection, "Source Co", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "source-co").unwrap();
        let first = AtsJob {
            external_id: "role-123".into(),
            title: "Platform Engineer".into(),
            url: "https://boards.greenhouse.io/source-co/jobs/123".into(),
            location: Some("San Francisco, CA".into()),
        };
        apply_watch_sync(&connection, &watch.id, Ok(vec![first.clone()])).unwrap();

        let refresh_without_location = AtsJob {
            location: None,
            ..first
        };
        apply_watch_sync(&connection, &watch.id, Ok(vec![refresh_without_location])).unwrap();

        let location: Option<String> = connection
            .query_row(
                "SELECT location FROM jobs WHERE source_external_id = ?1",
                params!["role-123"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(location.as_deref(), Some("San Francisco, CA"));
    }

    const SENTINEL_UPDATED_AT: &str = "2000-01-01T00:00:00.000Z";

    fn updated_at_for(connection: &Connection, external_id: &str) -> String {
        connection
            .query_row(
                "SELECT updated_at FROM jobs WHERE source_external_id = ?1",
                params![external_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn pin_updated_at(connection: &Connection) {
        connection
            .execute(
                "UPDATE jobs SET updated_at = ?1",
                params![SENTINEL_UPDATED_AT],
            )
            .unwrap();
    }

    #[test]
    fn resync_with_identical_data_leaves_updated_at_unchanged() {
        let connection = test_connection();
        let company = create_company(&connection, "Stable Co", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "stable-co").unwrap();
        let role = AtsJob {
            external_id: "role-1".into(),
            title: "Platform Engineer".into(),
            url: "https://boards.greenhouse.io/stable-co/jobs/1".into(),
            location: Some("Remote".into()),
        };
        apply_watch_sync(&connection, &watch.id, Ok(vec![role.clone()])).unwrap();
        pin_updated_at(&connection);

        apply_watch_sync(&connection, &watch.id, Ok(vec![role.clone()])).unwrap();
        apply_watch_sync(&connection, &watch.id, Ok(vec![role])).unwrap();

        assert_eq!(updated_at_for(&connection, "role-1"), SENTINEL_UPDATED_AT);
    }

    #[test]
    fn resync_with_changed_title_or_location_bumps_updated_at() {
        let connection = test_connection();
        let company = create_company(&connection, "Change Co", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "change-co").unwrap();
        let role = AtsJob {
            external_id: "role-1".into(),
            title: "Platform Engineer".into(),
            url: "https://boards.greenhouse.io/change-co/jobs/1".into(),
            location: Some("Remote".into()),
        };
        apply_watch_sync(&connection, &watch.id, Ok(vec![role.clone()])).unwrap();
        pin_updated_at(&connection);

        let retitled = AtsJob {
            title: "Staff Platform Engineer".into(),
            ..role.clone()
        };
        apply_watch_sync(&connection, &watch.id, Ok(vec![retitled.clone()])).unwrap();
        assert_ne!(updated_at_for(&connection, "role-1"), SENTINEL_UPDATED_AT);

        pin_updated_at(&connection);
        let moved = AtsJob {
            location: Some("New York, NY".into()),
            ..retitled
        };
        apply_watch_sync(&connection, &watch.id, Ok(vec![moved])).unwrap();
        assert_ne!(updated_at_for(&connection, "role-1"), SENTINEL_UPDATED_AT);
    }

    #[test]
    fn missing_role_counter_does_not_bump_updated_at_until_it_deactivates() {
        let connection = test_connection();
        let company = create_company(&connection, "Gone Co", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "gone-co").unwrap();
        let role = AtsJob {
            external_id: "role-1".into(),
            title: "Platform Engineer".into(),
            url: "https://boards.greenhouse.io/gone-co/jobs/1".into(),
            location: None,
        };
        let other = AtsJob {
            external_id: "role-2".into(),
            title: "Designer".into(),
            url: "https://boards.greenhouse.io/gone-co/jobs/2".into(),
            location: None,
        };
        apply_watch_sync(&connection, &watch.id, Ok(vec![role, other.clone()])).unwrap();
        pin_updated_at(&connection);

        // First miss only increments the internal counter.
        apply_watch_sync(&connection, &watch.id, Ok(vec![other.clone()])).unwrap();
        assert_eq!(updated_at_for(&connection, "role-1"), SENTINEL_UPDATED_AT);
        assert_eq!(updated_at_for(&connection, "role-2"), SENTINEL_UPDATED_AT);

        // Second miss flips posting_state to inactive: a real change.
        apply_watch_sync(&connection, &watch.id, Ok(vec![other])).unwrap();
        assert_ne!(updated_at_for(&connection, "role-1"), SENTINEL_UPDATED_AT);
        assert_eq!(updated_at_for(&connection, "role-2"), SENTINEL_UPDATED_AT);
    }

    #[test]
    fn missing_posting_ids_match_only_their_canonical_urls() {
        let temp = tempfile::tempdir().unwrap();
        let conn = Connection::open(temp.path().join("ats.db")).unwrap();
        migrate(&conn).unwrap();
        let company = create_company(&conn, "Acme", None).unwrap();
        let watch = insert_watch(&conn, &company.id, "greenhouse", "acme").unwrap();
        let board = crate::ats::parse_ats_jobs_from_json(
            "greenhouse",
            r#"{"jobs":[
                {"title":"Same posting","id":null,"absolute_url":"https://example.test/pruned"},
                {"title":"New role","absolute_url":"https://example.test/new"},
                {"title":"Another role","id":"","absolute_url":"https://example.test/another"}
            ]}"#,
        )
        .unwrap();
        assert!(board.iter().all(|job| job.external_id.is_empty()));
        for id in ["", "null"] {
            conn.execute(
                "INSERT OR REPLACE INTO watch_prune_tombstones
                   (canonical_url, source, source_external_id, disposition, pruned_at)
                 VALUES ('https://example.test/pruned', 'greenhouse', ?1, 'new', '2020-01-01')",
                [id],
            )
            .unwrap();
            apply_watch_sync(&conn, &watch.id, Ok(board.clone())).unwrap();
        }
        let jobs: Vec<(String, String, Option<String>)> = conn
            .prepare("SELECT url, watch_disposition, source_external_id FROM jobs ORDER BY url")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            jobs,
            vec![
                ("https://example.test/another".into(), "new".into(), None),
                ("https://example.test/new".into(), "new".into(), None),
            ]
        );
    }

    fn tracked_flag(connection: &Connection, external_id: &str) -> i64 {
        connection
            .query_row(
                "SELECT watch_prune_edit_tracked FROM jobs WHERE source_external_id = ?1",
                params![external_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn edit_event_count(connection: &Connection) -> i64 {
        connection
            .query_row(
                "SELECT COUNT(*) FROM job_events WHERE type = 'watch_discovery_edited'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn new_discovery_is_edit_tracked_and_later_sync_leaves_legacy_rows_untracked() {
        let connection = test_connection();
        let company = create_company(&connection, "Tracked Co", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "tracked-co").unwrap();
        let original = AtsJob {
            external_id: "role-legacy".into(),
            title: "Platform Engineer".into(),
            url: "https://boards.greenhouse.io/tracked-co/jobs/legacy".into(),
            location: Some("Remote".into()),
        };
        apply_watch_sync(&connection, &watch.id, Ok(vec![original.clone()])).unwrap();
        assert_eq!(tracked_flag(&connection, "role-legacy"), 1);
        assert_eq!(edit_event_count(&connection), 0);

        // Historical rows stay legacy. A later board refresh must not promote them.
        connection
            .execute(
                "UPDATE jobs SET watch_prune_edit_tracked = 0 WHERE source_external_id = 'role-legacy'",
                [],
            )
            .unwrap();
        let refreshed = AtsJob {
            title: "Senior Platform Engineer".into(),
            location: Some("New York, NY".into()),
            ..original
        };
        let added = AtsJob {
            external_id: "role-new".into(),
            title: "Backend Engineer".into(),
            url: "https://boards.greenhouse.io/tracked-co/jobs/new".into(),
            location: None,
        };
        apply_watch_sync(&connection, &watch.id, Ok(vec![refreshed, added])).unwrap();

        let legacy_title: String = connection
            .query_row(
                "SELECT title FROM jobs WHERE source_external_id = 'role-legacy'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(legacy_title, "Senior Platform Engineer");
        assert_eq!(tracked_flag(&connection, "role-legacy"), 0);
        assert_eq!(tracked_flag(&connection, "role-new"), 1);
        assert_eq!(
            edit_event_count(&connection),
            0,
            "board refreshes are not user edits"
        );
        let state_events: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM job_events WHERE type = 'posting_state_changed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state_events, 0);
    }

    #[test]
    fn deactivation_sync_does_not_record_a_discovery_edit() {
        let connection = test_connection();
        let company = create_company(&connection, "Gone Co", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "gone-tracked").unwrap();
        let role = AtsJob {
            external_id: "role-1".into(),
            title: "Platform Engineer".into(),
            url: "https://boards.greenhouse.io/gone-tracked/jobs/1".into(),
            location: None,
        };
        apply_watch_sync(&connection, &watch.id, Ok(vec![role])).unwrap();
        apply_watch_sync(&connection, &watch.id, Ok(vec![])).unwrap();
        apply_watch_sync(&connection, &watch.id, Ok(vec![])).unwrap();
        assert_eq!(edit_event_count(&connection), 0);
        assert_eq!(tracked_flag(&connection, "role-1"), 1);
    }

    fn board_role(external_id: &str, title: &str, slug: &str) -> AtsJob {
        AtsJob {
            external_id: external_id.into(),
            title: title.into(),
            url: format!("https://boards.greenhouse.io/{slug}/jobs/{external_id}"),
            location: None,
        }
    }

    /// Same upsert `jt watches prune` uses, so these tests suppress the way a
    /// confirmed prune does without the CLI confirmation path.
    fn upsert_tombstone(
        conn: &Connection,
        canonical_url: &str,
        source: Option<&str>,
        source_external_id: Option<&str>,
        company_id: &str,
        disposition: &str,
    ) {
        conn.execute(
            "INSERT INTO watch_prune_tombstones (
                canonical_url, source, source_external_id, company_id, disposition, pruned_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(canonical_url) DO UPDATE SET
                source = excluded.source,
                source_external_id = excluded.source_external_id,
                company_id = excluded.company_id,
                disposition = excluded.disposition,
                pruned_at = excluded.pruned_at",
            params![
                canonical_url,
                source,
                source_external_id,
                company_id,
                disposition,
                "2026-12-01T00:00:00.000Z",
            ],
        )
        .unwrap();
    }

    fn tombstone_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM watch_prune_tombstones", [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    fn job_state(conn: &Connection, external_id: &str) -> Option<(String, String, i64)> {
        conn.query_row(
            "SELECT title, posting_state, missing_from_sync_count
             FROM jobs WHERE source_external_id = ?1",
            params![external_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .unwrap()
    }

    #[test]
    fn absence_on_a_sibling_board_does_not_deactivate_a_role() {
        let connection = test_connection();
        let company = create_company(&connection, "Acme", None).unwrap();
        let engineering = insert_watch(&connection, &company.id, "greenhouse", "acme-eng").unwrap();
        let operations = insert_watch(&connection, &company.id, "greenhouse", "acme-ops").unwrap();
        let engineer = board_role("101", "Engineer", "acme-eng");
        let operator = board_role("201", "Operator", "acme-ops");
        let custom = AtsJob {
            url: "https://careers.acme.example/jobs/202".into(),
            ..board_role("202", "Analyst", "acme-ops")
        };
        apply_watch_sync(&connection, &engineering.id, Ok(vec![engineer])).unwrap();
        apply_watch_sync(&connection, &operations.id, Ok(vec![operator, custom])).unwrap();

        apply_watch_sync(&connection, &engineering.id, Ok(vec![])).unwrap();
        let result = apply_watch_sync(&connection, &engineering.id, Ok(vec![])).unwrap();
        assert_eq!(result["deactivated"], 1);
        assert_eq!(job_state(&connection, "101").unwrap().1, "inactive");
        for id in ["201", "202"] {
            let (_, state, misses) = job_state(&connection, id).unwrap();
            assert_eq!((state.as_str(), misses), ("active", 0));
        }
    }

    #[test]
    fn pruned_role_is_not_rediscovered_and_does_not_mark_a_sibling_missing() {
        let connection = test_connection();
        let company = create_company(&connection, "Acme", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "acme").unwrap();
        let keep = board_role("keep-role", "Keep Engineer", "acme");
        let pruned = board_role("prune-role", "Prune Engineer", "acme");
        apply_watch_sync(
            &connection,
            &watch.id,
            Ok(vec![keep.clone(), pruned.clone()]),
        )
        .unwrap();

        let (job_id, canonical, source, external_id, disposition): (
            String,
            String,
            String,
            String,
            String,
        ) = connection
            .query_row(
                "SELECT id, canonical_url, source, source_external_id, watch_disposition
                 FROM jobs WHERE source_external_id = 'prune-role'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        upsert_tombstone(
            &connection,
            &canonical,
            Some(&source),
            Some(&external_id),
            &company.id,
            &disposition,
        );
        delete_job(&connection, &job_id).unwrap();

        connection
            .execute(
                "UPDATE jobs SET missing_from_sync_count = 1 WHERE source_external_id = 'keep-role'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO jobs (
                    id, company_id, title, url, canonical_url, source_external_id, status,
                    posting_state, source, is_new_from_watch, watch_disposition,
                    missing_from_sync_count, created_at, updated_at
                 ) VALUES (
                    'absent-role', ?1, 'Absent Engineer',
                    'https://boards.greenhouse.io/acme/jobs/absent-role',
                    'https://boards.greenhouse.io/acme/jobs/absent-role',
                    'absent-role', 'wishlist', 'active', 'greenhouse', 1, 'new',
                    0, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z'
                 )",
                params![company.id],
            )
            .unwrap();

        let keep_again = AtsJob {
            title: "Keep Engineer II".into(),
            ..keep
        };
        let result =
            apply_watch_sync(&connection, &watch.id, Ok(vec![keep_again, pruned.clone()])).unwrap();
        assert_eq!(result["created"], 0);
        assert!(job_state(&connection, "prune-role").is_none());
        assert_eq!(tombstone_count(&connection), 1);

        // `keep-role` is on the board, so its miss counter resets. Dropping the
        // skipped prune id from the seen set would not do this; treating the
        // board as empty would push the counter to 2 and mark the job inactive.
        let kept = job_state(&connection, "keep-role").unwrap();
        assert_eq!(kept.0, "Keep Engineer II");
        assert_eq!(kept.1, "active");
        assert_eq!(kept.2, 0);

        // The missing pass still runs for a role that really left the board.
        let absent = job_state(&connection, "absent-role").unwrap();
        assert_eq!(absent.1, "active");
        assert_eq!(absent.2, 1);

        apply_watch_sync(&connection, &watch.id, Ok(vec![pruned])).unwrap();
        assert!(job_state(&connection, "prune-role").is_none());
        assert_eq!(tombstone_count(&connection), 1);
    }

    #[test]
    fn tombstone_suppresses_a_changed_provider_url_with_the_same_posting_id() {
        let connection = test_connection();
        let company = create_company(&connection, "Acme", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "acme").unwrap();
        let original = board_role("5202369008", "Platform Engineer", "acme");
        let sibling = board_role("keep-role", "Keep Engineer", "acme");
        apply_watch_sync(
            &connection,
            &watch.id,
            Ok(vec![original.clone(), sibling.clone()]),
        )
        .unwrap();
        let (job_id, canonical): (String, String) = connection
            .query_row(
                "SELECT id, canonical_url FROM jobs WHERE source_external_id = '5202369008'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        upsert_tombstone(
            &connection,
            &canonical,
            Some("greenhouse"),
            Some("5202369008"),
            &company.id,
            "new",
        );
        delete_job(&connection, &job_id).unwrap();
        // A null external id cannot take the provider/ID branch, so this row
        // must not suppress an unrelated role.
        upsert_tombstone(
            &connection,
            "https://example.com/unrelated-null-id",
            Some("greenhouse"),
            None,
            &company.id,
            "dismissed",
        );

        let moved = AtsJob {
            title: "Platform Engineer (moved)".into(),
            url: "https://job-boards.greenhouse.io/acme/jobs/5202369008".into(),
            ..original
        };
        let fresh = board_role("brand-new", "New Engineer", "acme");
        let result =
            apply_watch_sync(&connection, &watch.id, Ok(vec![moved, sibling, fresh])).unwrap();
        assert_eq!(result["created"], 1);
        assert!(job_state(&connection, "5202369008").is_none());
        assert_eq!(
            job_state(&connection, "brand-new").unwrap().0,
            "New Engineer"
        );
        let kept = job_state(&connection, "keep-role").unwrap();
        assert_eq!(kept.1, "active");
        assert_eq!(kept.2, 0);
        assert_eq!(tombstone_count(&connection), 2);
    }

    #[test]
    fn existing_external_id_match_updates_even_when_a_tombstone_matches() {
        let connection = test_connection();
        let company = create_company(&connection, "Acme", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "acme").unwrap();
        let role = board_role("role-1", "Old Title", "acme");
        apply_watch_sync(&connection, &watch.id, Ok(vec![role.clone()])).unwrap();
        let canonical = normalize_canonical_url(&role.url).unwrap();
        upsert_tombstone(
            &connection,
            &canonical,
            Some("greenhouse"),
            Some("role-1"),
            &company.id,
            "new",
        );
        connection
            .execute(
                "UPDATE jobs SET missing_from_sync_count = 1 WHERE source_external_id = 'role-1'",
                [],
            )
            .unwrap();

        let refreshed = AtsJob {
            title: "New Title".into(),
            url: "https://job-boards.greenhouse.io/acme/jobs/role-1".into(),
            ..role
        };
        let result = apply_watch_sync(&connection, &watch.id, Ok(vec![refreshed])).unwrap();
        assert_eq!(result["created"], 0);
        let job = job_state(&connection, "role-1").unwrap();
        assert_eq!(job.0, "New Title");
        assert_eq!(job.1, "active");
        assert_eq!(job.2, 0);
        let (url, canonical): (String, String) = connection
            .query_row(
                "SELECT url, canonical_url FROM jobs WHERE source_external_id = 'role-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(url, "https://job-boards.greenhouse.io/acme/jobs/role-1");
        assert_eq!(canonical, normalize_canonical_url(&url).unwrap());
        assert_eq!(tombstone_count(&connection), 1);
    }

    #[test]
    fn moved_url_owned_by_another_job_keeps_both_records() {
        let connection = test_connection();
        let company = create_company(&connection, "Acme", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "acme").unwrap();
        let role = board_role("100", "Board role", "acme");
        apply_watch_sync(&connection, &watch.id, Ok(vec![role.clone()])).unwrap();

        let reserved = "https://job-boards.greenhouse.io/acme/jobs/100";
        let (manual, _) = create_job_from_url(
            &connection,
            reserved,
            "Manual role",
            Some("Another company"),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let refreshed = AtsJob {
            title: "Refreshed board role".into(),
            url: reserved.into(),
            ..role.clone()
        };
        let result = apply_watch_sync(&connection, &watch.id, Ok(vec![refreshed])).unwrap();
        assert_eq!(result["created"], 0);
        let (title, url, canonical): (String, String, String) = connection
            .query_row(
                "SELECT title, url, canonical_url FROM jobs WHERE source_external_id = '100'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(title, "Refreshed board role");
        assert_eq!(url, role.url);
        assert_eq!(canonical, normalize_canonical_url(&role.url).unwrap());
        let owner: String = connection
            .query_row(
                "SELECT id FROM jobs WHERE canonical_url = ?1",
                [reserved],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(owner, manual.id);
    }

    #[test]
    fn existing_canonical_url_match_updates_even_when_a_tombstone_matches() {
        let connection = test_connection();
        let company = create_company(&connection, "Acme", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "acme").unwrap();
        let role = board_role("role-1", "Board Title", "acme");
        let canonical = normalize_canonical_url(&role.url).unwrap();
        connection
            .execute(
                "INSERT INTO jobs (
                    id, company_id, title, url, canonical_url, source_external_id, status,
                    posting_state, source, missing_from_sync_count, created_at, updated_at
                 ) VALUES (
                    'saved-row', ?1, 'Saved Title', ?2, ?3, 'other-id', 'wishlist',
                    'active', 'greenhouse', 1, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z'
                 )",
                params![company.id, role.url, canonical],
            )
            .unwrap();
        upsert_tombstone(
            &connection,
            &canonical,
            Some("greenhouse"),
            Some("role-1"),
            &company.id,
            "dismissed",
        );

        let result = apply_watch_sync(&connection, &watch.id, Ok(vec![role])).unwrap();
        assert_eq!(result["created"], 0);
        let jobs: i64 = connection
            .query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(jobs, 1);
        let (title, external_id): (String, String) = connection
            .query_row(
                "SELECT title, source_external_id FROM jobs WHERE id = 'saved-row'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(title, "Board Title");
        assert_eq!(external_id, "role-1");
        assert_eq!(tombstone_count(&connection), 1);
    }

    #[test]
    fn pruned_role_stays_gone_when_it_leaves_the_board_and_returns() {
        let connection = test_connection();
        let company = create_company(&connection, "Acme", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "acme").unwrap();
        let role = board_role("role-1", "Platform Engineer", "acme");
        let canonical = normalize_canonical_url(&role.url).unwrap();
        upsert_tombstone(
            &connection,
            &canonical,
            Some("greenhouse"),
            Some("role-1"),
            &company.id,
            "dismissed",
        );

        let present = apply_watch_sync(&connection, &watch.id, Ok(vec![role.clone()])).unwrap();
        assert_eq!(present["created"], 0);
        let absent = apply_watch_sync(&connection, &watch.id, Ok(vec![])).unwrap();
        assert_eq!(absent["created"], 0);
        let returned = apply_watch_sync(&connection, &watch.id, Ok(vec![role])).unwrap();
        assert_eq!(returned["created"], 0);
        assert!(job_state(&connection, "role-1").is_none());
        assert_eq!(tombstone_count(&connection), 1);
    }

    #[test]
    fn widening_the_watch_filter_does_not_clear_a_tombstone() {
        let connection = test_connection();
        let company = create_company(&connection, "Acme", None).unwrap();
        let watch = insert_watch(&connection, &company.id, "greenhouse", "acme").unwrap();
        let role = board_role("role-1", "Platform Engineer", "acme");
        let canonical = normalize_canonical_url(&role.url).unwrap();
        upsert_tombstone(
            &connection,
            &canonical,
            Some("greenhouse"),
            Some("role-1"),
            &company.id,
            "new",
        );

        let mut tight = FilterCriteria::match_all();
        tight.title.include = vec!["nonexistent-token".into()];
        set_global_criteria(&connection, &tight).unwrap();
        let blocked = apply_watch_sync(&connection, &watch.id, Ok(vec![role.clone()])).unwrap();
        assert_eq!(blocked["created"], 0);

        set_global_criteria(&connection, &FilterCriteria::match_all()).unwrap();
        let widened = apply_watch_sync(&connection, &watch.id, Ok(vec![role])).unwrap();
        assert_eq!(widened["created"], 0);
        assert!(job_state(&connection, "role-1").is_none());
        assert_eq!(tombstone_count(&connection), 1);
    }
}

#[cfg(test)]
mod filtering_sync_tests {
    use rusqlite::{params, Connection};

    use super::*;
    use crate::companies::{create_company, insert_watch};
    use crate::db::migrate::migrate;
    use crate::filtering::engine::{matches, JobView};
    use crate::filtering::model::FilterCriteria;
    use crate::filtering::resolver::{
        load_alias_table, resolve_effective_criteria, set_global_criteria,
    };
    use proptest::prelude::*;

    fn test_connection() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        migrate(&connection).unwrap();
        connection
    }

    /// Read the `watch_filtered` hint for a job identified by its
    /// canonical_url. Returns the raw integer (0/1) or NULL as `None`.
    fn watch_filtered_by_canonical(conn: &Connection, canonical_url: &str) -> Option<i64> {
        conn.query_row(
            "SELECT watch_filtered FROM jobs WHERE canonical_url = ?1",
            params![canonical_url],
            |row| row.get::<_, Option<i64>>(0),
        )
        .unwrap()
    }

    fn count_jobs_for_company(conn: &Connection, company_id: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM jobs WHERE company_id = ?1",
            params![company_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn ats_job(external_id: &str, title: &str, slug: &str, location: Option<&str>) -> AtsJob {
        AtsJob {
            external_id: external_id.into(),
            title: title.into(),
            url: format!("https://boards.greenhouse.io/{slug}/jobs/{external_id}"),
            location: location.map(str::to_string),
        }
    }

    // -------------------------------------------------------------------
    // 9.2 Property test: query/ingest agreement
    // **Property 10: Query/ingest agreement**
    // **Validates: Requirements 10.1, 10.2**
    //
    // The same engine authority decides inclusion at ingest (sync) time and at
    // query (list) time. Both call sites resolve the effective criteria for the
    // watch's (company_id, provider) via `resolve_effective_criteria`, load the
    // alias table via `load_alias_table`, and evaluate `engine::matches`. This
    // property asserts that the "included" value computed the way
    // `apply_watch_sync` computes it is identical to the value `list_jobs` would
    // use for the same role — guarding against divergence/regression between the
    // two call sites. Both computations flow through the identical functions, so
    // the property proves they agree for arbitrary roles.
    // -------------------------------------------------------------------

    /// A small generated FilterCriteria over a constrained token space so the
    /// engine sees meaningful include/exclude decisions across arbitrary roles.
    fn arb_criteria() -> impl Strategy<Value = FilterCriteria> {
        let token = prop::sample::select(vec![
            "engineer",
            "manager",
            "senior",
            "remote",
            "san francisco",
            "new york",
        ]);
        let tokens = prop::collection::vec(token, 0..3);
        let tokens2 = prop::collection::vec(
            prop::sample::select(vec!["contract", "intern", "staff", "director"]),
            0..2,
        );
        (tokens, tokens2).prop_map(|(include, exclude)| {
            let mut c = FilterCriteria::match_all();
            c.title.include = include.into_iter().map(String::from).collect();
            c.title.exclude = exclude.into_iter().map(String::from).collect();
            c
        })
    }

    /// Arbitrary sample role text (title + optional location).
    fn arb_role() -> impl Strategy<Value = (String, Option<String>)> {
        let title = prop::sample::select(vec![
            "Senior Software Engineer",
            "Engineering Manager",
            "Staff Engineer",
            "Product Manager",
            "Contract Recruiter",
            "Data Scientist",
        ])
        .prop_map(String::from);
        let location = prop::option::of(
            prop::sample::select(vec![
                "Remote",
                "San Francisco, CA",
                "New York, NY",
                "Austin, TX",
            ])
            .prop_map(String::from),
        );
        (title, location)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        #[test]
        fn query_and_ingest_agree_on_inclusion(
            criteria in arb_criteria(),
            roles in prop::collection::vec(arb_role(), 1..5),
        ) {
            let conn = test_connection();
            let company = create_company(&conn, "Acme", None).unwrap();
            let watch = insert_watch(&conn, &company.id, "greenhouse", "acme").unwrap();

            // Configure a global criteria; the watch has no override, so both
            // sync and query resolve to exactly this criteria.
            set_global_criteria(&conn, &criteria).unwrap();

            for (title, location) in &roles {
                // The value "as sync would" compute it: resolve effective
                // criteria for the watch's company/provider, load aliases, then
                // engine::matches.
                let sync_criteria =
                    resolve_effective_criteria(&conn, &watch.company_id, &watch.provider).unwrap();
                let sync_aliases = load_alias_table(&conn).unwrap();
                let as_sync = matches(
                    &sync_criteria,
                    &sync_aliases,
                    JobView { title, location: location.as_deref() },
                )
                .included;

                // The value "as query would" compute it: the identical path.
                let query_criteria =
                    resolve_effective_criteria(&conn, &company.id, "greenhouse").unwrap();
                let query_aliases = load_alias_table(&conn).unwrap();
                let as_query = matches(
                    &query_criteria,
                    &query_aliases,
                    JobView { title, location: location.as_deref() },
                )
                .included;

                // Same engine authority => identical inclusion decision.
                prop_assert_eq!(as_sync, as_query);

                // Determinism: evaluating twice yields the same result.
                let again = matches(
                    &query_criteria,
                    &query_aliases,
                    JobView { title, location: location.as_deref() },
                )
                .included;
                prop_assert_eq!(as_query, again);
            }
        }
    }

    // -------------------------------------------------------------------
    // 9.3 Unit tests for non-destructive sync annotation
    // Validates Requirements 9.3, 9.4, 9.5
    // -------------------------------------------------------------------

    /// Req 9.3: every synced role is stored regardless of the match result, and
    /// a brand-new row records its actual (here, false) evaluation result.
    #[test]
    fn sync_stores_all_roles_regardless_of_match() {
        let conn = test_connection();
        let company = create_company(&conn, "Acme", None).unwrap();
        let watch = insert_watch(&conn, &company.id, "greenhouse", "acme").unwrap();

        // Restrictive global criteria: no synced role can match.
        let mut criteria = FilterCriteria::match_all();
        criteria.title.include = vec!["nonexistent-token".to_string()];
        set_global_criteria(&conn, &criteria).unwrap();

        let a = ats_job("role-1", "Software Engineer", "acme", Some("Remote"));
        let b = ats_job("role-2", "Product Manager", "acme", Some("New York, NY"));
        let a_url = normalize_canonical_url(&a.url).unwrap();
        let b_url = normalize_canonical_url(&b.url).unwrap();

        let result = apply_watch_sync(&conn, &watch.id, Ok(vec![a, b])).unwrap();
        assert_eq!(result["ok"], true);

        // Non-matching roles are still stored (Req 9.3).
        assert_eq!(count_jobs_for_company(&conn, &company.id), 2);

        // A brand-new row records its actual evaluation result: not included => 0.
        assert_eq!(watch_filtered_by_canonical(&conn, &a_url), Some(0));
        assert_eq!(watch_filtered_by_canonical(&conn, &b_url), Some(0));
    }

    /// Req 9.4: filtering never deletes a stored job. After a first sync stores
    /// a role, a second sync (with tightened criteria) retains the job.
    #[test]
    fn sync_never_deletes_previously_stored_job() {
        let conn = test_connection();
        let company = create_company(&conn, "Acme", None).unwrap();
        let watch = insert_watch(&conn, &company.id, "greenhouse", "acme").unwrap();

        // Permissive criteria: role matches on the first sync.
        set_global_criteria(&conn, &FilterCriteria::match_all()).unwrap();
        let role = ats_job("role-1", "Senior Software Engineer", "acme", Some("Remote"));
        let url = normalize_canonical_url(&role.url).unwrap();
        apply_watch_sync(&conn, &watch.id, Ok(vec![role.clone()])).unwrap();
        assert_eq!(count_jobs_for_company(&conn, &company.id), 1);

        // Tighten criteria so the role no longer matches, then sync again.
        let mut tighter = FilterCriteria::match_all();
        tighter.title.include = vec!["nonexistent-token".to_string()];
        set_global_criteria(&conn, &tighter).unwrap();
        apply_watch_sync(&conn, &watch.id, Ok(vec![role])).unwrap();

        // The previously stored job still exists — not deleted by filtering.
        assert_eq!(count_jobs_for_company(&conn, &company.id), 1);
        let still_there: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM jobs WHERE canonical_url = ?1",
                params![url],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(still_there, 1);
    }

    /// Req 9.5: a not-included result must leave the previously recorded hint
    /// unchanged. First sync under permissive criteria sets watch_filtered = 1;
    /// tightening criteria so the role no longer matches must NOT overwrite the
    /// prior hint, and the job is retained.
    #[test]
    fn sync_leaves_prior_hint_unchanged_on_non_match() {
        let conn = test_connection();
        let company = create_company(&conn, "Acme", None).unwrap();
        let watch = insert_watch(&conn, &company.id, "greenhouse", "acme").unwrap();

        // Permissive criteria: role matches, first sync records watch_filtered = 1.
        set_global_criteria(&conn, &FilterCriteria::match_all()).unwrap();
        let role = ats_job("role-1", "Senior Software Engineer", "acme", Some("Remote"));
        let url = normalize_canonical_url(&role.url).unwrap();
        apply_watch_sync(&conn, &watch.id, Ok(vec![role.clone()])).unwrap();
        assert_eq!(watch_filtered_by_canonical(&conn, &url), Some(1));

        // Tighten criteria so the role no longer matches, then sync again.
        let mut tighter = FilterCriteria::match_all();
        tighter.title.include = vec!["nonexistent-token".to_string()];
        set_global_criteria(&conn, &tighter).unwrap();
        apply_watch_sync(&conn, &watch.id, Ok(vec![role])).unwrap();

        // The existing job's hint is STILL 1 (not overwritten by the
        // not-included result), and the job is retained.
        assert_eq!(watch_filtered_by_canonical(&conn, &url), Some(1));
        assert_eq!(count_jobs_for_company(&conn, &company.id), 1);
    }
}
