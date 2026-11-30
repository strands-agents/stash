//! What a memory source loads when its mount starts.

use std::num::NonZeroUsize;
use std::time::{SystemTime, UNIX_EPOCH};

use stash_backend::{
    FilterOp, HydrationPlan, ListRequest, MetadataFilter, NamespaceScope, SearchRequest,
};

use stash_backend::Selector;

use crate::config::{MemoryConfig, filter};
use crate::ops::created_at_filter;

/// The queries that each memory source loads, in each of its namespaces, in
/// addition to the configured ones.
///
/// An agent knows least on its first turn, and a customer does not know which
/// queries would help it. These cover the standing facts about a person that
/// change an answer whatever was asked. A config cannot turn them off, because
/// that gives the agent a worse first turn and says nothing. Each query is one
/// call in each namespace at each mount start, so a query goes in the list only
/// when an eval shows that it changes an answer.
pub const PROFILE_QUERIES: [&str; 4] = [
    "What strong preferences, dislikes, or bad past experiences has the user mentioned?",
    "What long-term goals, plans, or commitments has the user described?",
    "What is the user's job, role, employer, and professional situation?",
    "What health conditions, diagnoses, allergies, or medications does the user have?",
];

/// The results of each profile query, and of a configured query with no limit.
const PROFILE_QUERY_RESULTS: NonZeroUsize = NonZeroUsize::new(10).expect("ten is not zero");

/// The records that the default listing of a namespace loads.
const DEFAULT_LISTING_RECORDS: NonZeroUsize = NonZeroUsize::new(25).expect("25 is not zero");

/// The days that the default listing goes back.
const DEFAULT_LISTING_DAYS: i64 = 7;

/// A folder for each namespace, the listings, and the searches.
pub(crate) fn plan(config: &MemoryConfig) -> HydrationPlan {
    let directories = config
        .namespaces
        .iter()
        .filter_map(|namespace| namespace.path().cloned())
        .collect();
    HydrationPlan::default()
        .with_directories(directories)
        .with_listings(listings(config))
        .with_searches(searches(config))
}

/// The listing selectors, or with no `prefetch`, the recent records of each
/// namespace.
fn listings(config: &MemoryConfig) -> Vec<ListRequest> {
    match &config.prefetch {
        None => {
            let window = vec![created_at_within_days(DEFAULT_LISTING_DAYS)];
            config
                .namespaces
                .iter()
                .map(|namespace| {
                    ListRequest::in_scope((**namespace).clone())
                        .with_limit(DEFAULT_LISTING_RECORDS)
                        .with_filters(window.clone())
                })
                .collect()
        }
        Some(selectors) => selectors
            .iter()
            .filter(|selector| selector.query.is_none())
            .map(|selector| {
                ListRequest {
                    limit: selector.limit,
                    ..ListRequest::in_scope((*selector.from).clone())
                }
                .with_filters(filters(selector))
            })
            .collect(),
    }
}

fn created_at_within_days(days: i64) -> MetadataFilter {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        });
    created_at_filter(FilterOp::GreaterThan, now - days * 86_400)
}

/// The profile queries in each namespace, then the configured queries.
///
/// One call for each query. A second pass with the text of each hit would
/// double the calls of each mount for records that the first pass found.
fn searches(config: &MemoryConfig) -> Vec<SearchRequest> {
    let mut configured: Vec<SearchRequest> = config
        .prefetch
        .iter()
        .flatten()
        .filter_map(configured_search)
        .collect();
    let mut searches = Vec::with_capacity(PROFILE_QUERIES.len() * config.namespaces.len());
    for query in PROFILE_QUERIES {
        for namespace in &config.namespaces {
            let scope: &NamespaceScope = namespace;
            // A configured copy of this query with no filter is the same call,
            // so it runs once, at the larger limit. A copy with a filter is
            // another call: to fold it would drop the filter.
            let mut limit = PROFILE_QUERY_RESULTS;
            configured.retain(|candidate| {
                let same = candidate.query == query
                    && &candidate.scope == scope
                    && candidate.filters.is_empty();
                if same {
                    limit = limit.max(candidate.limit);
                }
                !same
            });
            searches.push(SearchRequest::new(query, scope.clone(), limit));
        }
    }
    searches.extend(configured);
    searches
}

fn configured_search(selector: &Selector) -> Option<SearchRequest> {
    let query = selector.query.as_deref()?;
    let limit = selector.limit.unwrap_or(PROFILE_QUERY_RESULTS);
    Some(SearchRequest::new(query, (*selector.from).clone(), limit).with_filters(filters(selector)))
}

fn filters(selector: &Selector) -> Vec<MetadataFilter> {
    selector.filters.iter().map(filter).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::CREATED_AT_KEY;
    use stash_backend::{Field, Namespace, Predicate, When};
    use stash_backend::{FilterValue, NonBlank};

    /// The namespace `path` and each one below it.
    fn subtree(path: &str) -> Namespace {
        Namespace::try_from(format!("/{path}/*")).unwrap()
    }

    fn config(namespaces: &[&str], prefetch: Option<Vec<Selector>>) -> MemoryConfig {
        MemoryConfig {
            namespaces: namespaces.iter().map(|path| subtree(path)).collect(),
            prefetch,
            ..MemoryConfig::direct("mem-abcdefghij")
        }
    }

    fn listing(from: &str, limit: usize) -> Selector {
        Selector {
            from: subtree(from),
            query: None,
            filters: Vec::new(),
            limit: NonZeroUsize::new(limit),
        }
    }

    fn query(from: &str, text: &str, limit: Option<usize>) -> Selector {
        Selector {
            from: subtree(from),
            query: Some(NonBlank::try_from(text.to_string()).unwrap()),
            filters: Vec::new(),
            limit: limit.and_then(NonZeroUsize::new),
        }
    }

    /// `createdAt >= 2023-11-14T22:13:20Z`, which is Unix second 1_700_000_000.
    fn since_1_700_000_000() -> Predicate {
        Predicate {
            field: Field::CreatedAt,
            op: FilterOp::GreaterThanOrEquals,
            value: When::try_from("2023-11-14T22:13:20Z".to_string()).unwrap(),
        }
    }

    fn since(secs: i64) -> MetadataFilter {
        created_at_filter(FilterOp::GreaterThanOrEquals, secs)
    }

    /// The searches that are not profile queries: those bury what each test is about.
    fn configured_only(plan: &HydrationPlan) -> Vec<&SearchRequest> {
        plan.searches()
            .into_iter()
            .filter(|search| !PROFILE_QUERIES.contains(&search.query.as_str()))
            .collect()
    }

    fn now_secs() -> i64 {
        i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap()
    }

    #[test]
    fn each_listing_selector_lists_its_namespace_with_its_cap_and_filters() {
        let windowed = Selector {
            filters: vec![since_1_700_000_000()],
            ..listing("team/facts", 2)
        };
        let plan = plan(&config(
            &["actor/alice", "team/facts"],
            Some(vec![listing("actor/alice", 5), windowed]),
        ));

        let listed: Vec<(String, Option<usize>, usize)> = plan
            .listings()
            .iter()
            .map(|listing| {
                (
                    listing.scope.to_string(),
                    listing.limit.map(NonZeroUsize::get),
                    listing.filters.len(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("/actor/alice/*".to_string(), Some(5), 0),
                ("/team/facts/*".to_string(), Some(2), 1)
            ]
        );
        assert_eq!(
            plan.directories
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["actor/alice", "team/facts"],
            "each namespace is a folder before anything is listed"
        );
    }

    #[test]
    fn a_query_selector_is_a_search_and_not_a_listing() {
        let plan = plan(&config(
            &["actor/alice"],
            Some(vec![query("actor/alice", "deployment context", None)]),
        ));
        assert!(plan.listings().is_empty());
        let configured = configured_only(&plan);
        assert_eq!(configured.len(), 1);
        assert_eq!(configured[0].query, "deployment context");
        assert_eq!(
            configured[0].limit, PROFILE_QUERY_RESULTS,
            "a query with no limit takes the default of 10"
        );
    }

    #[test]
    fn a_query_selector_keeps_its_limit_and_its_filters() {
        let filtered = Selector {
            filters: vec![since_1_700_000_000()],
            ..query("team/facts", "team conventions", Some(2))
        };
        let plan = plan(&config(&["team/facts"], Some(vec![filtered])));
        let configured = configured_only(&plan);
        assert_eq!(configured[0].limit.get(), 2);
        assert_eq!(configured[0].filters, [since(1_700_000_000)]);
    }

    #[test]
    fn an_empty_prefetch_lists_nothing_and_still_runs_the_profile_queries() {
        let plan = plan(&config(&["actor/alice"], Some(Vec::new())));
        assert!(plan.listings().is_empty());
        assert_eq!(plan.searches().len(), PROFILE_QUERIES.len());
        assert!(configured_only(&plan).is_empty());
    }

    #[test]
    fn with_no_prefetch_each_namespace_lists_its_recent_records_up_to_the_default() {
        let before = now_secs();
        let plan = plan(&MemoryConfig::direct("mem-abcdefghij"));

        assert_eq!(
            plan.listings().len(),
            1,
            "the whole memory is one namespace"
        );
        let listing = &plan.listings()[0];
        assert_eq!(listing.scope, NamespaceScope::All);
        assert_eq!(listing.limit, NonZeroUsize::new(25));
        let [filter] = listing.filters.as_slice() else {
            panic!("one window, not {:?}", listing.filters);
        };
        assert_eq!(filter.key, CREATED_AT_KEY);
        assert_eq!(filter.op, FilterOp::GreaterThan);
        let FilterValue::DateTime(secs) = filter.value else {
            panic!("createdAt is a date, not {:?}", filter.value);
        };
        assert!(
            (secs - (before - 7 * 86_400)).abs() <= 60,
            "about now-7d: {secs}"
        );
    }

    #[test]
    fn each_profile_query_runs_once_in_each_namespace() {
        let plan = plan(&config(&["actor/alice", "team/facts"], None));
        assert_eq!(plan.searches().len(), PROFILE_QUERIES.len() * 2);
        let pairs: std::collections::BTreeSet<(&str, String)> = plan
            .searches()
            .into_iter()
            .map(|search| (search.query.as_str(), search.scope.to_string()))
            .collect();
        assert_eq!(
            pairs.len(),
            plan.searches().len(),
            "no pair is searched twice"
        );
        assert_eq!(plan.searches()[0].query, PROFILE_QUERIES[0]);
        assert_eq!(plan.searches()[0].limit, PROFILE_QUERY_RESULTS);
    }

    #[test]
    fn a_configured_profile_query_runs_once_at_the_larger_limit_unless_it_has_a_filter() {
        let repeat = query("actor/alice", PROFILE_QUERIES[2], Some(40));
        let plan_of = |selector: Selector| plan(&config(&["actor/alice"], Some(vec![selector])));

        let folded = plan_of(repeat.clone());
        let same: Vec<&SearchRequest> = folded
            .searches()
            .into_iter()
            .filter(|search| search.query == PROFILE_QUERIES[2])
            .collect();
        assert_eq!(same.len(), 1, "one call, not two");
        assert_eq!(same[0].limit.get(), 40);

        let filtered = plan_of(Selector {
            filters: vec![since_1_700_000_000()],
            ..repeat
        });
        let same: Vec<&SearchRequest> = filtered
            .searches()
            .into_iter()
            .filter(|search| search.query == PROFILE_QUERIES[2])
            .collect();
        assert_eq!(
            same.len(),
            2,
            "a filter makes another call; to fold it drops the filter"
        );
        assert!(same.iter().any(|search| search.filters.is_empty()));
        assert!(same.iter().any(|search| search.filters.len() == 1));
    }
}
