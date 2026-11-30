use super::*;
use stash_backend::testing::FakeSource;
use stash_backend::{BackendFilePath, Content, HydrationPlan};

const WROTE_AT: SystemTime = SystemTime::UNIX_EPOCH;

fn t(secs: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
}

fn root(path: &str) -> MountRoot {
    MountRoot::new(StashDirPath::parse(path).unwrap()).unwrap()
}

fn file(path: &str) -> StashFilePath {
    StashFilePath::parse(path).unwrap()
}

fn dir(path: &str) -> StashDirPath {
    StashDirPath::parse(path).unwrap()
}

fn backend(path: &str) -> BackendFilePath {
    BackendFilePath::parse(path).unwrap()
}

/// An index over `roots`, each with no refresh interval of its own, and each
/// root kept.
fn index(roots: &[&str], max_bytes: usize, default_ttl: Option<Duration>) -> Index {
    with_refresh_intervals(
        roots.iter().map(|r| (*r, None)).collect(),
        max_bytes,
        default_ttl,
    )
}

fn with_refresh_intervals(
    roots: Vec<(&str, Option<Duration>)>,
    max_bytes: usize,
    default_ttl: Option<Duration>,
) -> Index {
    let sources: Vec<SourceSpec> = roots
        .iter()
        .map(|(r, interval)| {
            let fake = FakeSource::at_root(root(r));
            let fake = match interval {
                Some(interval) => fake.with_refresh_interval(*interval),
                None => fake,
            };
            SourceSpec::new(root(r), Arc::new(fake), HydrationPlan::default())
        })
        .collect();
    let limits = Limits {
        max_bytes,
        refresh_interval: default_ttl,
        expiry_interval: None,
    };
    let mut index = Index::new(&sources, limits);
    for (r, _) in &roots {
        index.preserve(&mut Change::default(), dir(r));
    }
    index
}

fn record(path: &str, id: &str, bytes: &[u8]) -> BackendEntry {
    BackendEntry::new(id, backend(path)).with_content(Content::new(bytes.to_vec()))
}

fn place(index: &mut Index, source: usize, entry: BackendEntry, now: Instant) -> Change {
    let mut change = Change::default();
    index.insert(&mut change, source, entry, now, WROTE_AT);
    change
}

fn place_snapshot(index: &mut Index, source: usize, path: &str, bytes: &[u8]) -> Change {
    let mut change = Change::default();
    index.insert_snapshot(
        &mut change,
        source,
        &backend(path),
        Arc::from(bytes),
        Instant::now(),
        WROTE_AT,
    );
    change
}

fn written(change: &Change) -> Vec<String> {
    change.writes.keys().map(ToString::to_string).collect()
}

fn removed(change: &Change) -> Vec<String> {
    change
        .removed_files
        .iter()
        .map(ToString::to_string)
        .collect()
}

fn removed_dirs(change: &Change) -> Vec<String> {
    change
        .removed_dirs
        .iter()
        .map(ToString::to_string)
        .collect()
}

fn key(source: usize, id: &str) -> Key {
    Key {
        source,
        id: id.into(),
    }
}

#[test]
fn placing_a_record_writes_it_and_placing_it_again_writes_only_new_bytes() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, None);

    let first = place(&mut index, 0, record("a.md", "a", b"one"), now);
    let same = place(&mut index, 0, record("a.md", "a", b"one"), now);
    let changed = place(&mut index, 0, record("a.md", "a", b"two"), now);

    assert_eq!(written(&first), ["memory/a.md"]);
    assert!(same.is_empty(), "the same bytes are not written again");
    assert_eq!(written(&changed), ["memory/a.md"]);
    assert_eq!(
        &*changed.writes[&file("memory/a.md")].bytes,
        b"two",
        "the change carries the new bytes"
    );
}

#[test]
fn a_placed_record_keeps_its_path_when_its_source_moves_it() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, None);
    place(&mut index, 0, record("a.md", "a", b"one"), now);

    let mut change = Change::default();
    let placed = index.insert(&mut change, 0, record("b.md", "a", b"one"), now, WROTE_AT);

    assert_eq!(placed, Placed::At(file("memory/a.md")));
}

#[test]
fn a_record_whose_path_is_taken_goes_to_its_disambiguated_path() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, None);
    place(&mut index, 0, record("facts/same.md", "aaa", b"a"), now);
    let second =
        record("facts/same.md", "bbb", b"b").with_disambiguated_path(backend("facts/same__bbb.md"));

    let mut change = Change::default();
    let placed = index.insert(&mut change, 0, second, now, WROTE_AT);

    assert_eq!(placed, Placed::At(file("memory/facts/same__bbb.md")));
    assert_eq!(written(&change), ["memory/facts/same__bbb.md"]);
}

#[test]
fn a_path_that_differs_from_a_taken_one_only_by_case_is_taken_until_that_file_leaves() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, None);
    place(&mut index, 0, record("Team/Notes.md", "aaa", b"a"), now);
    let second =
        record("team/notes.md", "bbb", b"b").with_disambiguated_path(backend("team/notes__bbb.md"));

    let mut change = Change::default();
    let placed = index.insert(&mut change, 0, second, now, WROTE_AT);

    assert_eq!(placed, Placed::At(file("memory/team/notes__bbb.md")));
    index.forget([&file("memory/Team/Notes.md")]);
    let third = record("team/notes.md", "ccc", b"c");
    let placed = index.insert(&mut Change::default(), 0, third, now, WROTE_AT);
    assert_eq!(placed, Placed::At(file("memory/team/notes.md")));
}

#[test]
fn a_record_whose_path_and_alternative_are_taken_is_not_placed() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, None);
    place(&mut index, 0, record("same.md", "aaa", b"a"), now);
    place(&mut index, 0, record("other.md", "ccc", b"c"), now);
    let third = record("same.md", "bbb", b"b").with_disambiguated_path(backend("other.md"));

    let mut change = Change::default();
    let placed = index.insert(&mut change, 0, third, now, WROTE_AT);

    assert_eq!(placed, Placed::Taken);
    assert!(change.is_empty());
}

#[test]
fn two_sources_with_the_same_native_id_stay_distinct() {
    let now = Instant::now();
    let mut index = index(&["one", "two"], 1024, None);

    place(&mut index, 0, record("a.md", "same", b"1"), now);
    place(&mut index, 1, record("a.md", "same", b"2"), now);

    let (files, _) = index.paths();
    let mut files: Vec<String> = files.iter().map(ToString::to_string).collect();
    files.sort();
    assert_eq!(files, ["one/a.md", "two/a.md"]);
}

#[test]
fn a_file_cannot_take_the_name_of_a_directory() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, None);
    place(&mut index, 0, record("sub/x.md", "x", b"x"), now);

    let mut change = Change::default();
    let placed = index.insert(&mut change, 0, record("sub", "y", b"y"), now, WROTE_AT);

    assert_eq!(placed, Placed::Taken);
}

#[test]
fn a_file_cannot_sit_below_another_file() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, None);
    place(&mut index, 0, record("a.md", "a", b"a"), now);

    let mut change = Change::default();
    let placed = index.insert(
        &mut change,
        0,
        record("a.md/b.md", "b", b"b"),
        now,
        WROTE_AT,
    );

    assert_eq!(placed, Placed::Taken);
}

#[test]
fn a_file_cannot_take_the_name_of_a_declared_directory() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, None);
    index.preserve(&mut Change::default(), dir("memory/sub"));

    let mut change = Change::default();
    let placed = index.insert(&mut change, 0, record("sub", "s", b"s"), now, WROTE_AT);

    assert_eq!(placed, Placed::Taken);
}

#[test]
fn an_entry_with_no_content_places_nothing() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, None);

    let mut change = Change::default();
    let placed = index.insert(
        &mut change,
        0,
        BackendEntry::new("a", backend("a.md")),
        now,
        WROTE_AT,
    );

    assert_eq!(placed, Placed::NoContent);
    assert!(change.is_empty());
}

#[test]
fn a_declared_directory_is_in_the_plan_even_with_no_file() {
    let mut index = index(&["memory"], 1024, None);

    let mut change = Change::default();
    index.preserve(&mut change, dir("memory/team/runbooks"));

    assert_eq!(
        change
            .dirs
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["memory/team/runbooks"]
    );
    let (_, dirs) = index.paths();
    for kept in ["memory", "memory/team", "memory/team/runbooks"] {
        assert!(
            dirs.contains(&dir(kept)),
            "{kept} is a path of the projection"
        );
    }
}

#[test]
fn evicting_the_last_file_of_a_directory_removes_the_directory_too() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, None);
    place(&mut index, 0, record("sub/deep/x.md", "x", &[0; 6]), now);

    let change = place(&mut index, 0, record("y.md", "y", &[0; 6]), now);

    assert_eq!(removed(&change), ["memory/sub/deep/x.md"]);
    assert_eq!(removed_dirs(&change), ["memory/sub", "memory/sub/deep"]);
    let (_, dirs) = index.paths();
    assert!(!dirs.contains(&dir("memory/sub")));
}

#[test]
fn a_source_root_and_the_directories_above_it_stay_when_its_last_file_leaves() {
    let now = Instant::now();
    let mut index = index(&["gateway/web-search/web", "memory"], 10, None);
    place(&mut index, 0, record("hits/x.md", "x", &[0; 6]), now);

    // A file of the other source evicts x, the last file under `web`.
    let change = place(&mut index, 1, record("y.md", "y", &[0; 6]), now);

    assert_eq!(removed_dirs(&change), ["gateway/web-search/web/hits"]);
    let (_, dirs) = index.paths();
    for kept in ["gateway", "gateway/web-search", "gateway/web-search/web"] {
        assert!(dirs.contains(&dir(kept)), "{kept} stays");
    }
}

#[test]
fn a_declared_directory_stays_when_its_last_file_leaves() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, None);
    index.preserve(&mut Change::default(), dir("memory/sub"));
    place(&mut index, 0, record("sub/deep/x.md", "x", &[0; 6]), now);

    let change = place(&mut index, 0, record("y.md", "y", &[0; 6]), now);

    assert_eq!(removed_dirs(&change), ["memory/sub/deep"]);
    let (_, dirs) = index.paths();
    assert!(dirs.contains(&dir("memory/sub")));
}

#[test]
fn a_directory_that_a_record_made_stays_once_it_is_also_declared() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, None);
    place(&mut index, 0, record("sub/x.md", "x", &[0; 6]), now);
    index.preserve(&mut Change::default(), dir("memory/sub"));

    let change = place(&mut index, 0, record("y.md", "y", &[0; 6]), now);

    assert_eq!(removed(&change), ["memory/sub/x.md"]);
    assert!(change.removed_dirs.is_empty());
}

#[test]
fn a_directory_emptied_and_filled_again_in_one_plan_is_not_removed() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, None);
    place(&mut index, 0, record("sub/x.md", "x", &[0; 6]), now);

    // y evicts x and empties sub. z evicts y and fills sub again.
    let mut change = Change::default();
    index.insert(&mut change, 0, record("y.md", "y", &[0; 6]), now, WROTE_AT);
    index.insert(
        &mut change,
        0,
        record("sub/z.md", "z", &[0; 6]),
        now,
        WROTE_AT,
    );

    assert!(change.removed_dirs.is_empty(), "{:?}", change.removed_dirs);
    assert_eq!(
        written(&change),
        ["memory/sub/z.md"],
        "y left in the same change"
    );
    assert_eq!(removed(&change), ["memory/sub/x.md", "memory/y.md"]);
}

#[test]
fn a_snapshot_counts_in_the_budget_and_is_evicted_as_a_record_is() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, None);
    let change = place_snapshot(&mut index, 0, "a.md", &[0; 6]);
    assert_eq!(written(&change), ["memory/a.md"]);
    assert_eq!(change.writes[&file("memory/a.md")].kind, Kind::Snapshot);
    assert_eq!(index.stats().cache_bytes, 6);

    let change = place(&mut index, 0, record("b.md", "b", &[0; 6]), now);

    assert_eq!(removed(&change), ["memory/a.md"]);
    assert_eq!(index.stats().cache_bytes, 6);
}

#[test]
fn a_new_snapshot_evicts_an_older_one_in_a_mount_with_no_record() {
    let mut index = index(&["tools"], 10, None);
    place_snapshot(&mut index, 0, "first.json", &[0; 6]);

    let change = place_snapshot(&mut index, 0, "second.json", &[0; 6]);

    assert_eq!(removed(&change), ["tools/first.json"]);
    assert_eq!(index.stats().cache_bytes, 6);
}

#[test]
fn a_snapshot_larger_than_the_budget_never_appears() {
    let mut index = index(&["memory"], 10, None);
    let mut change = Change::default();

    let placed = index.insert_snapshot(
        &mut change,
        0,
        &backend("big.json"),
        Arc::from(&[0; 20][..]),
        Instant::now(),
        WROTE_AT,
    );

    assert_eq!(placed, Placed::TooLarge);
    assert!(
        change.is_empty(),
        "a snapshot that cannot fit is not written"
    );
    assert_eq!(index.stats().cache_bytes, 0);
}

#[test]
fn a_refused_snapshot_at_the_path_of_a_record_leaves_the_record() {
    let mut index = index(&["memory"], 10, None);
    place(
        &mut index,
        0,
        record("t/x.txt", "x", b"rec"),
        Instant::now(),
    );
    let mut change = Change::default();

    let refused = index.refuse_snapshot(&mut change, 0, &backend("t/x.txt"));

    assert_eq!(refused, Placed::Taken);
    assert!(change.is_empty(), "the record stays on disk");
    assert_eq!(index.stats().cache_bytes, 3);
}

#[test]
fn a_record_larger_than_the_budget_never_appears() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, None);

    let mut change = Change::default();
    let placed = index.insert(
        &mut change,
        0,
        record("big.md", "big", &[0; 20]),
        now,
        WROTE_AT,
    );

    assert_eq!(placed, Placed::TooLarge);
    assert!(change.is_empty(), "a record that cannot fit is not written");
    assert_eq!(index.stats().cache_bytes, 0);
}

#[test]
fn a_record_that_grows_past_the_budget_leaves_the_projection() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, None);
    place(&mut index, 0, record("a.md", "a", &[0; 4]), now);

    let mut change = Change::default();
    let placed = index.insert(&mut change, 0, record("a.md", "a", &[0; 20]), now, WROTE_AT);

    assert_eq!(placed, Placed::TooLarge);
    assert_eq!(removed(&change), ["memory/a.md"]);
    assert_eq!(index.stats().cache_bytes, 0);
}

#[test]
fn the_least_recently_used_record_is_evicted_first() {
    let now = Instant::now();
    let mut index = index(&["memory"], 12, None);
    place(&mut index, 0, record("a.md", "a", &[0; 4]), now);
    place(&mut index, 0, record("b.md", "b", &[0; 4]), now);
    // Placing a again makes b the oldest.
    place(&mut index, 0, record("a.md", "a", &[0; 4]), now);
    place(&mut index, 0, record("c.md", "c", &[0; 4]), now);

    let change = place(&mut index, 0, record("d.md", "d", &[0; 4]), now);

    assert_eq!(removed(&change), ["memory/b.md"]);
}

#[test]
fn a_refresh_keeps_the_place_of_a_record_in_the_eviction_order() {
    let now = Instant::now();
    let mut index = index(&["memory"], 12, None);
    place(&mut index, 0, record("a.md", "a", &[0; 4]), now);
    place(&mut index, 0, record("b.md", "b", &[0; 4]), now);
    place(&mut index, 0, record("c.md", "c", &[0; 4]), now);
    index.refreshed(
        &mut Change::default(),
        &key(0, "a"),
        Arc::from(&[1; 4][..]),
        now,
        WROTE_AT,
    );

    let change = place(&mut index, 0, record("d.md", "d", &[0; 4]), now);

    assert_eq!(removed(&change), ["memory/a.md"]);
}

#[test]
fn an_eviction_frees_a_fifth_of_the_budget_so_the_next_record_fits_without_one() {
    let now = Instant::now();
    let mut index = index(&["memory"], 100, None);
    for n in 0..10 {
        place(
            &mut index,
            0,
            record(&format!("{n}.md"), &n.to_string(), &[0; 10]),
            now,
        );
    }

    let change = place(&mut index, 0, record("10.md", "10", &[0; 10]), now);
    assert_eq!(removed(&change), ["memory/0.md", "memory/1.md"]);
    assert_eq!(index.stats().cache_bytes, 90);

    let change = place(&mut index, 0, record("11.md", "11", &[0; 10]), now);
    assert!(removed(&change).is_empty(), "{:?}", removed(&change));
}

fn ten_records_of_ten_bytes(max_bytes: usize) -> Index {
    let mut index = index(&["memory"], max_bytes, None);
    for n in 0..10 {
        place(
            &mut index,
            0,
            record(&format!("{n}.md"), &n.to_string(), &[0; 10]),
            Instant::now(),
        );
    }
    index
}

#[test]
fn a_compaction_to_a_percent_removes_the_least_recently_used_records_down_to_it() {
    let mut index = ten_records_of_ten_bytes(100);
    let mut change = Change::default();

    let compacted = index.compact(&mut change, Some(50.0));

    let expected = Compacted {
        files: 5,
        freed: 50,
        bytes: 50,
        max_bytes: 100,
    };
    assert_eq!(compacted, Ok(expected));
    assert_eq!(
        removed(&change),
        [
            "memory/0.md",
            "memory/1.md",
            "memory/2.md",
            "memory/3.md",
            "memory/4.md"
        ]
    );
}

#[test]
fn a_compaction_to_more_than_the_records_fill_removes_nothing() {
    let mut index = ten_records_of_ten_bytes(1000);
    let mut change = Change::default();

    let compacted = index.compact(&mut change, Some(50.0));

    assert_eq!(compacted.map(|c| (c.files, c.bytes)), Ok((0, 100)));
    assert!(change.is_empty());
}

#[test]
fn a_compaction_with_no_target_evicts_down_to_the_eviction_target_of_the_mount() {
    let mut index = ten_records_of_ten_bytes(100);
    let mut change = Change::default();

    let compacted = index.compact(&mut change, None);

    assert_eq!(compacted.map(|c| (c.files, c.bytes)), Ok((2, 80)));
}

#[test]
fn a_compaction_to_a_percent_outside_0_to_100_is_refused_and_removes_nothing() {
    let mut index = ten_records_of_ten_bytes(100);
    for percent in [-1.0, 100.5, f64::NAN] {
        let mut change = Change::default();

        let compacted = index.compact(&mut change, Some(percent));

        assert!(compacted.is_err(), "{percent} is refused");
        assert!(change.is_empty());
    }
}

#[test]
fn the_eviction_target_rounds_to_the_nearest_byte() {
    use super::eviction::target_eviction_bytes;
    assert_eq!(target_eviction_bytes(12, 80.0), 10, "9.6 rounds up");
    assert_eq!(target_eviction_bytes(11, 80.0), 9, "8.8 rounds up");
    assert_eq!(target_eviction_bytes(13, 80.0), 10, "10.4 rounds down");
    assert_eq!(target_eviction_bytes(0, 80.0), 0);
}

#[test]
fn an_eviction_for_a_large_record_frees_the_room_that_it_needs() {
    let now = Instant::now();
    let mut index = index(&["memory"], 100, None);
    for n in 0..10 {
        place(
            &mut index,
            0,
            record(&format!("{n}.md"), &n.to_string(), &[0; 10]),
            now,
        );
    }

    let change = place(&mut index, 0, record("big.md", "big", &[0; 50]), now);

    assert_eq!(removed(&change).len(), 5);
    assert_eq!(index.stats().cache_bytes, 100);
}

#[test]
fn a_read_makes_a_record_the_most_recently_used() {
    let now = Instant::now();
    let mut index = index(&["memory"], 12, None);
    place(&mut index, 0, record("a.md", "a", &[0; 4]), now);
    place(&mut index, 0, record("b.md", "b", &[0; 4]), now);
    place(&mut index, 0, record("c.md", "c", &[0; 4]), now);

    let read = index.read(&file("memory/a.md"), Instant::now());
    let change = place(&mut index, 0, record("d.md", "d", &[0; 4]), now);

    assert_eq!(
        read,
        Some(SourceRead {
            source: 0,
            bytes: 4
        })
    );
    assert_eq!(
        removed(&change),
        ["memory/b.md"],
        "a stays, because it was read"
    );
}

#[test]
fn a_read_of_a_snapshot_counts_and_a_read_of_a_virtual_file_does_not() {
    let mut index = index(&["memory", "tools"], 100, None);
    place_snapshot(&mut index, 1, "t.json", &[0; 7]);
    let page = file("_sources/memory.md");
    index.put_virtual(
        &mut Change::default(),
        &page,
        Arc::from(&b"x"[..]),
        WROTE_AT,
    );

    assert_eq!(
        index.read(&file("tools/t.json"), Instant::now()),
        Some(SourceRead {
            source: 1,
            bytes: 7
        })
    );
    assert_eq!(
        index.read(&page, Instant::now()),
        None,
        "no source holds a page"
    );
    assert_eq!(index.read(&file("memory/gone.md"), Instant::now()), None);
}

#[test]
fn replacing_a_record_does_not_count_its_bytes_twice() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, None);
    place(&mut index, 0, record("a.md", "a", &[0; 6]), now);

    let change = place(&mut index, 0, record("a.md", "a", &[1; 6]), now);

    assert!(
        change.removed_files.is_empty(),
        "the record does not evict itself"
    );
    assert_eq!(index.stats().cache_bytes, 6);
}

#[test]
fn a_virtual_file_is_not_counted_and_not_evicted() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, None);
    let page = file("_sources/memory.md");
    assert!(index.put_virtual(
        &mut Change::default(),
        &page,
        Arc::from(&[0u8; 8][..]),
        WROTE_AT
    ));

    place(&mut index, 0, record("a.md", "a", &[0; 6]), now);
    let change = place(&mut index, 0, record("b.md", "b", &[0; 6]), now);

    assert_eq!(removed(&change), ["memory/a.md"]);
    assert_eq!(index.stats().cache_bytes, 6, "only the record counts");
    let (files, _) = index.paths();
    assert!(files.contains(&page));
}

#[test]
fn a_virtual_file_is_written_again_only_when_its_bytes_change() {
    let mut index = index(&["memory"], 10, None);
    let page = file("_sources/memory.md");

    let mut first = Change::default();
    index.put_virtual(&mut first, &page, Arc::from(&b"one"[..]), WROTE_AT);
    let mut same = Change::default();
    index.put_virtual(&mut same, &page, Arc::from(&b"one"[..]), WROTE_AT);
    let mut changed = Change::default();
    index.put_virtual(&mut changed, &page, Arc::from(&b"two"[..]), WROTE_AT);

    assert_eq!(written(&first), ["_sources/memory.md"]);
    assert!(same.is_empty());
    assert_eq!(written(&changed), ["_sources/memory.md"]);
    assert_eq!(first.writes[&page].mtime, WROTE_AT);
}

#[test]
fn a_virtual_file_does_not_replace_a_record_or_a_directory() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, None);
    place(&mut index, 0, record("sub/a.md", "a", b"a"), now);

    let mut change = Change::default();
    assert!(!index.put_virtual(
        &mut change,
        &file("memory/sub/a.md"),
        Arc::from(&b"x"[..]),
        WROTE_AT
    ));
    assert!(!index.put_virtual(
        &mut change,
        &file("memory/sub"),
        Arc::from(&b"x"[..]),
        WROTE_AT
    ));
    assert!(change.is_empty());
}

#[test]
fn a_file_is_dated_by_the_wall_time_of_its_write_and_not_by_its_source() {
    let now = Instant::now();
    let wall = t(900);
    let mut index = index(&["memory"], 1024, None);
    let mut both = record("both.md", "both", b"b");
    both.created_at = Some(t(10));
    both.updated_at = Some(t(20));
    let mut created = record("created.md", "created", b"c");
    created.created_at = Some(t(10));
    let undated = record("undated.md", "undated", b"u");

    let mut change = Change::default();
    for entry in [both, created, undated] {
        index.insert(&mut change, 0, entry, now, wall);
    }

    let mtime = |path: &str| change.writes[&file(path)].mtime;
    for path in ["memory/both.md", "memory/created.md", "memory/undated.md"] {
        assert_eq!(
            mtime(path),
            wall,
            "{path}: the date of the source does not reach the file"
        );
    }
}

#[test]
fn a_record_is_due_for_refresh_after_the_default_interval() {
    let now = Instant::now();
    let interval = Duration::from_secs(5);
    let mut index = index(&["memory"], 1024, Some(interval));
    place(&mut index, 0, record("a.md", "a", b"a"), now);

    assert!(
        index
            .take_due_refreshes(now + interval - Duration::from_millis(1), 16)
            .is_empty()
    );
    assert_eq!(index.take_due_refreshes(now + interval, 16), [key(0, "a")]);
}

#[test]
fn a_sources_own_refresh_interval_overrides_the_default() {
    let now = Instant::now();
    let mut index = with_refresh_intervals(
        vec![("memory", Some(Duration::from_secs(60)))],
        1024,
        Some(Duration::from_secs(5)),
    );
    place(&mut index, 0, record("a.md", "a", b"a"), now);

    assert!(
        index
            .take_due_refreshes(now + Duration::from_secs(30), 16)
            .is_empty()
    );
    assert_eq!(
        index.take_due_refreshes(now + Duration::from_secs(60), 16),
        [key(0, "a")]
    );
}

#[test]
fn a_snapshot_is_never_refreshed() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, Some(Duration::from_secs(5)));
    place_snapshot(&mut index, 0, "a.md", b"a");

    assert!(
        index
            .take_due_refreshes(now + Duration::from_secs(3600), 16)
            .is_empty()
    );
}

#[test]
fn a_record_of_a_source_that_cannot_get_is_never_refreshed() {
    let now = Instant::now();
    let web = FakeSource::at_root(root("web")).without_get();
    let sources = [SourceSpec::new(
        root("web"),
        Arc::new(web),
        HydrationPlan::default(),
    )];
    let limits = Limits {
        max_bytes: 1024,
        refresh_interval: Some(Duration::from_secs(5)),
        expiry_interval: None,
    };
    let mut index = Index::new(&sources, limits);
    place(&mut index, 0, record("a.md", "a", b"a"), now);

    assert!(
        index
            .take_due_refreshes(now + Duration::from_secs(3600), 16)
            .is_empty(),
        "no fetch can refresh it"
    );
    assert_eq!(index.next_due(now), None, "nothing is ever due");
}

#[test]
fn the_next_due_time_is_the_first_refresh_or_one_shortest_interval_away_if_sooner() {
    let now = Instant::now();
    let (short, long) = (Duration::from_secs(10), Duration::from_secs(60));
    let mut index = with_refresh_intervals(vec![("a", Some(short)), ("b", Some(long))], 1024, None);
    place(&mut index, 1, record("b.md", "b", b"b"), now);
    let late = now + Duration::from_secs(55);

    assert_eq!(
        index.next_due(now),
        Some(now + short),
        "a record of source a placed after now can expire then"
    );
    assert_eq!(index.next_due(late), Some(now + long), "the first expiry");
}

#[test]
fn a_zero_refresh_interval_never_refreshes_a_record() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, Some(Duration::ZERO));
    place(&mut index, 0, record("a.md", "a", b"a"), now);

    assert!(
        index
            .take_due_refreshes(now + Duration::from_secs(3600), 16)
            .is_empty()
    );
}

#[test]
fn a_record_with_no_refresh_is_still_evicted_by_the_budget() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, None);
    place(&mut index, 0, record("a.md", "a", &[0; 6]), now);

    let change = place(&mut index, 0, record("b.md", "b", &[0; 6]), now);

    assert_eq!(removed(&change), ["memory/a.md"]);
}

#[test]
fn a_refreshed_record_is_due_again_one_interval_later() {
    let now = Instant::now();
    let interval = Duration::from_secs(5);
    let mut index = index(&["memory"], 1024, Some(interval));
    place(&mut index, 0, record("a.md", "a", b"a"), now);

    let at = now + interval;
    assert_eq!(index.take_due_refreshes(at, 16), [key(0, "a")]);
    assert!(
        index.take_due_refreshes(at, 16).is_empty(),
        "once in each interval"
    );
    assert_eq!(index.take_due_refreshes(at + interval, 16), [key(0, "a")]);
}

#[test]
fn only_records_past_their_refresh_interval_are_due_earliest_first() {
    let now = Instant::now();
    let interval = Duration::from_secs(5);
    let mut index = index(&["memory"], 1024, Some(interval));
    place(&mut index, 0, record("b.md", "b", b"b"), now);
    place(
        &mut index,
        0,
        record("a.md", "a", b"a"),
        now + Duration::from_secs(1),
    );
    place(
        &mut index,
        0,
        record("c.md", "c", b"c"),
        now + Duration::from_secs(10),
    );

    let due = index.take_due_refreshes(now + Duration::from_secs(6), 16);

    assert_eq!(due, [key(0, "b"), key(0, "a")]);
}

#[test]
fn one_take_never_returns_more_than_its_cap() {
    let now = Instant::now();
    let interval = Duration::from_secs(5);
    let mut index = index(&["memory"], 1024, Some(interval));
    for id in ["a", "b", "c"] {
        place(&mut index, 0, record(&format!("{id}.md"), id, b"x"), now);
    }

    assert_eq!(index.take_due_refreshes(now + interval, 2).len(), 2);
    assert_eq!(index.take_due_refreshes(now + interval, 2).len(), 1);
}

#[test]
fn placing_a_record_again_moves_its_one_refresh_to_the_new_time() {
    let now = Instant::now();
    let interval = Duration::from_secs(5);
    let mut index = index(&["memory"], 1024, Some(interval));
    place(&mut index, 0, record("a.md", "a", b"a"), now);

    let later = now + Duration::from_secs(3);
    place(&mut index, 0, record("a.md", "a", b"a"), later);

    assert!(index.take_due_refreshes(now + interval, 16).is_empty());
    assert_eq!(
        index.take_due_refreshes(later + interval, 16),
        [key(0, "a")]
    );
}

#[test]
fn an_evicted_record_is_no_longer_refreshed() {
    let now = Instant::now();
    let interval = Duration::from_secs(5);
    let mut index = index(&["memory"], 10, Some(interval));
    place(&mut index, 0, record("a.md", "a", &[0; 6]), now);
    place(&mut index, 0, record("b.md", "b", &[0; 6]), now);

    assert_eq!(index.take_due_refreshes(now + interval, 16), [key(0, "b")]);
}

#[test]
fn a_refresh_writes_the_new_bytes_of_a_record_at_its_path() {
    let now = Instant::now();
    let interval = Duration::from_secs(5);
    let mut index = index(&["memory"], 1024, Some(interval));
    let mut entry = record("a.md", "a", b"old");
    entry.updated_at = Some(t(7));
    place(&mut index, 0, entry, now);

    let mut change = Change::default();
    index.refreshed(
        &mut change,
        &key(0, "a"),
        Arc::from(&b"new"[..]),
        now + interval,
        t(900),
    );

    assert_eq!(written(&change), ["memory/a.md"]);
    let write = &change.writes[&file("memory/a.md")];
    assert_eq!(&*write.bytes, b"new");
    assert_eq!(
        write.mtime,
        t(900),
        "the date of the write, not of the record"
    );
}

#[test]
fn a_refresh_with_the_same_bytes_writes_nothing() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, Some(Duration::from_secs(5)));
    place(&mut index, 0, record("a.md", "a", b"same"), now);

    let mut change = Change::default();
    index.refreshed(
        &mut change,
        &key(0, "a"),
        Arc::from(&b"same"[..]),
        now,
        WROTE_AT,
    );

    assert!(change.is_empty());
}

#[test]
fn a_refresh_of_a_record_that_left_changes_nothing() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, Some(Duration::from_secs(5)));
    place(&mut index, 0, record("a.md", "a", &[0; 6]), now);
    place(&mut index, 0, record("b.md", "b", &[0; 6]), now);

    let mut change = Change::default();
    let refreshed = index.refreshed(
        &mut change,
        &key(0, "a"),
        Arc::from(&b"new"[..]),
        now,
        WROTE_AT,
    );

    assert_eq!(refreshed, None);
    assert!(change.is_empty());
    let (files, _) = index.paths();
    assert!(!files.contains(&file("memory/a.md")));
}

#[test]
fn a_refresh_that_grows_past_the_budget_removes_the_record_and_says_so() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, Some(Duration::from_secs(5)));
    place(&mut index, 0, record("a.md", "a", &[0; 4]), now);

    let mut change = Change::default();
    let refreshed = index.refreshed(
        &mut change,
        &key(0, "a"),
        Arc::from(&[0u8; 20][..]),
        now,
        WROTE_AT,
    );

    assert_eq!(refreshed, Some(Placed::TooLarge));
    assert_eq!(removed(&change), ["memory/a.md"]);
    assert_eq!(index.stats().cache_bytes, 0);
}

#[test]
fn a_later_removal_in_one_change_cancels_an_earlier_write() {
    let mut change = Change::default();
    change.write(
        file("memory/a.md"),
        Write {
            bytes: Arc::from(&b"a"[..]),
            mtime: WROTE_AT,
            digest: [0; 32],
            kind: Kind::Virtual,
        },
    );
    change.remove_file(file("memory/a.md"));
    change.remove_dir(dir("memory/sub"));

    assert!(change.writes.is_empty());
    assert_eq!(removed(&change), ["memory/a.md"]);
    assert_eq!(removed_dirs(&change), ["memory/sub"]);
}

#[test]
fn a_later_write_in_one_change_cancels_an_earlier_removal() {
    let mut change = Change::default();
    change.remove_file(file("memory/sub/a.md"));
    change.remove_dir(dir("memory/sub"));
    change.write(
        file("memory/sub/a.md"),
        Write {
            bytes: Arc::from(&b"a"[..]),
            mtime: WROTE_AT,
            digest: [0; 32],
            kind: Kind::Virtual,
        },
    );

    assert!(change.removed_files.is_empty());
    assert!(change.removed_dirs.is_empty());
    assert_eq!(written(&change), ["memory/sub/a.md"]);
}

#[test]
fn the_stats_count_each_sources_files_apart_from_the_files_that_stash_writes() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, None);
    place(&mut index, 0, record("sub/a.md", "a", &[0; 3]), now);
    index.put_virtual(
        &mut Change::default(),
        &file("_sources/memory.md"),
        Arc::from(&[0u8; 5][..]),
        WROTE_AT,
    );

    assert_eq!(
        index.stats(),
        Stats {
            sources: vec![SourceStats {
                root: root("memory"),
                files: FileCount { files: 1, bytes: 3 },
            }],
            stash: FileCount { files: 1, bytes: 5 },
            cache_bytes: 3,
            cache_max_bytes: 1024,
        },
        "the record counts under its source, and only it counts in the cache"
    );
}

fn restored(path: &str, kind: Kind, bytes: &[u8], written_at: SystemTime) -> RestoredFile {
    RestoredFile {
        words: Words::default(),
        path: file(path),
        kind,
        digest: Sha256::digest(bytes).into(),
        len: bytes.len(),
        mtime: WROTE_AT,
        written_at,
    }
}

#[test]
fn a_prune_removes_each_record_placed_before_the_cutoff_and_keeps_the_rest() {
    let start = Instant::now();
    let mut index = index(&["memory"], 100, None);
    place(&mut index, 0, record("old.md", "old", &[0; 10]), start);
    place(
        &mut index,
        0,
        record("new.md", "new", &[0; 10]),
        start + Duration::from_secs(10),
    );
    let mut change = Change::default();

    let pruned = index.prune(&mut change, Some(start + Duration::from_secs(5)));

    let expected = Compacted {
        files: 1,
        freed: 10,
        bytes: 10,
        max_bytes: 100,
    };
    assert_eq!(pruned, expected);
    assert_eq!(removed(&change), ["memory/old.md"]);
}

#[test]
fn a_refresh_keeps_the_age_of_a_record_and_a_new_placement_resets_it() {
    let start = Instant::now();
    let later = start + Duration::from_secs(10);
    let cutoff = Some(start + Duration::from_secs(5));
    let mut index = index(&["memory"], 100, None);
    place(
        &mut index,
        0,
        record("refreshed.md", "refreshed", b"old"),
        start,
    );
    place(&mut index, 0, record("found.md", "found", b"same"), start);
    index.refreshed(
        &mut Change::default(),
        &key(0, "refreshed"),
        Arc::from(&b"new"[..]),
        later,
        WROTE_AT,
    );
    place(&mut index, 0, record("found.md", "found", b"same"), later);
    let mut change = Change::default();

    index.prune(&mut change, cutoff);

    assert_eq!(removed(&change), ["memory/refreshed.md"]);
}

#[test]
fn a_prune_removes_a_snapshot_placed_before_the_cutoff_and_keeps_virtual_files() {
    let mut index = index(&["memory"], 100, None);
    let before = Instant::now();
    place_snapshot(&mut index, 0, "result.json", &[0; 7]);
    let page = file("_sources/memory.md");
    index.put_virtual(
        &mut Change::default(),
        &page,
        Arc::from(&b"x"[..]),
        WROTE_AT,
    );

    let mut kept = Change::default();
    let early = index.prune(&mut kept, Some(before));
    let mut change = Change::default();
    let pruned = index.prune(&mut change, Some(Instant::now() + Duration::from_secs(60)));

    assert_eq!(early.files, 0, "the snapshot was placed after the cutoff");
    assert!(kept.is_empty());
    assert_eq!(pruned.files, 1);
    assert_eq!(removed(&change), ["memory/result.json"]);
}

#[test]
fn a_prune_with_a_cutoff_older_than_the_clock_removes_nothing() {
    let mut index = ten_records_of_ten_bytes(100);
    let mut change = Change::default();

    let pruned = index.prune(&mut change, None);

    assert_eq!((pruned.files, pruned.bytes), (0, 100));
    assert!(change.is_empty());
}

#[test]
fn a_restored_record_is_dated_by_its_last_write_for_a_prune() {
    let now = Instant::now();
    let wall = SystemTime::now();
    let mut index = index(&["memory"], 100, None);
    let hour_ago = wall - Duration::from_secs(3600);
    let files = vec![
        restored(
            "memory/old.md",
            Kind::Record { id: "old".into() },
            &[0; 10],
            hour_ago,
        ),
        restored(
            "memory/new.md",
            Kind::Record { id: "new".into() },
            &[0; 10],
            wall,
        ),
    ];
    index.restore(&mut Change::default(), Restored { files }, now, wall);
    let mut change = Change::default();

    index.prune(&mut change, now.checked_sub(Duration::from_secs(60)));

    assert_eq!(removed(&change), ["memory/old.md"]);
}

#[test]
fn a_restored_record_keeps_the_rest_of_its_refresh_interval_and_is_not_written_again() {
    let now = Instant::now();
    let wall = SystemTime::now();
    let interval = Duration::from_secs(5);
    let mut index = index(&["memory"], 1024, Some(interval));
    let three_seconds_ago = wall - Duration::from_secs(3);
    let mut change = Change::default();

    index.restore(
        &mut change,
        Restored {
            files: vec![restored(
                "memory/a.md",
                Kind::Record { id: "a".into() },
                b"a",
                three_seconds_ago,
            )],
        },
        now,
        wall,
    );

    assert!(change.is_empty(), "a restored file is already on disk");
    assert!(
        index
            .take_due_refreshes(now + Duration::from_secs(1), 16)
            .is_empty()
    );
    assert_eq!(
        index.take_due_refreshes(now + Duration::from_secs(2), 16),
        [key(0, "a")]
    );
    let entry = record("a.md", "a", b"a");
    let change = place(&mut index, 0, entry, now);
    assert!(
        change.is_empty(),
        "the same record from its source changes nothing"
    );
}

#[test]
fn a_restored_snapshot_counts_in_the_budget_and_can_be_evicted() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, None);

    index.restore(
        &mut Change::default(),
        Restored {
            files: vec![restored(
                "memory/_tools_results/t/1/out.json",
                Kind::Snapshot,
                &[0; 6],
                SystemTime::now(),
            )],
        },
        now,
        SystemTime::now(),
    );
    let stats = index.stats();
    let change = place(&mut index, 0, record("a.md", "a", &[0; 6]), now);

    assert_eq!(stats.sources[0].files, FileCount { files: 1, bytes: 6 });
    assert_eq!(stats.cache_bytes, 6);
    assert_eq!(removed(&change), ["memory/_tools_results/t/1/out.json"]);
}

#[test]
fn a_restored_file_larger_than_the_budget_is_removed_and_the_rest_stays() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, None);
    let mut change = Change::default();
    // The big file is the newest, so an eviction would take the record first.
    let hour_ago = SystemTime::now() - Duration::from_secs(3600);
    let files = vec![
        restored(
            "memory/big.json",
            Kind::Snapshot,
            &[0; 20],
            SystemTime::now(),
        ),
        restored(
            "memory/a.md",
            Kind::Record { id: "a".into() },
            &[0; 4],
            hour_ago,
        ),
    ];

    index.restore(&mut change, Restored { files }, now, SystemTime::now());

    assert_eq!(removed(&change), ["memory/big.json"]);
    assert_eq!(index.stats().cache_bytes, 4, "the record stays");
}

#[test]
fn a_restored_file_of_a_source_that_did_not_start_stays_out_of_the_index() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, None);
    let mut change = Change::default();

    index.restore(
        &mut change,
        Restored {
            files: vec![restored(
                "web/hit.md",
                Kind::Record { id: "hit".into() },
                b"hit",
                SystemTime::now(),
            )],
        },
        now,
        SystemTime::now(),
    );

    assert!(
        change.is_empty(),
        "its file stays on disk for a later start"
    );
    assert!(index.paths().0.is_empty());
}

#[test]
fn restored_records_over_the_budget_are_evicted_down_to_the_target() {
    let now = Instant::now();
    let mut index = index(&["memory"], 90, None);
    let mut change = Change::default();
    let files = (0..10)
        .map(|n| {
            restored(
                &format!("memory/{n}.md"),
                Kind::Record {
                    id: n.to_string().into(),
                },
                &[0; 10],
                SystemTime::now(),
            )
        })
        .collect();

    index.restore(&mut change, Restored { files }, now, SystemTime::now());

    assert_eq!(removed(&change).len(), 3);
    assert_eq!(index.stats().cache_bytes, 70, "at most 72, the target");
}

#[test]
fn restored_records_that_do_not_fit_a_smaller_budget_are_evicted() {
    let now = Instant::now();
    let mut index = index(&["memory"], 4, None);
    let mut change = Change::default();
    let files = ["memory/a.md", "memory/b.md"]
        .into_iter()
        .map(|path| {
            let id = path.trim_start_matches("memory/");
            restored(
                path,
                Kind::Record { id: id.into() },
                &[0; 3],
                SystemTime::now(),
            )
        })
        .collect();

    index.restore(&mut change, Restored { files }, now, SystemTime::now());

    assert_eq!(removed(&change).len(), 1);
    assert_eq!(index.stats().cache_bytes, 3);
}

#[test]
fn an_undated_record_keeps_the_date_that_it_got_in_an_earlier_run() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1024, None);
    let mut change = Change::default();
    let mut kept = restored(
        "memory/a.md",
        Kind::Record { id: "a".into() },
        b"a",
        SystemTime::now(),
    );
    kept.mtime = t(5);
    index.restore(
        &mut change,
        Restored { files: vec![kept] },
        now,
        SystemTime::now(),
    );

    let change = place(&mut index, 0, record("a.md", "a", b"a"), now);

    assert!(
        change.is_empty(),
        "the same undated record is not written again: {:?}",
        written(&change)
    );
}

#[test]
fn the_records_of_a_source_are_its_own_and_no_virtual_file() {
    let mut index = index(&["one", "two"], 1 << 20, None);
    let now = Instant::now();
    place(&mut index, 0, record("a.md", "a", b"a"), now);
    place(&mut index, 1, record("b.md", "b", b"b"), now);
    place_snapshot(&mut index, 0, "r.json", b"{}");
    index.put_virtual(
        &mut Change::default(),
        &file("_sources/one.md"),
        Arc::from(&b"page"[..]),
        WROTE_AT,
    );

    let mut of_one: Vec<String> = index.records_of(0).map(ToString::to_string).collect();
    of_one.sort();

    assert_eq!(of_one, ["one/a.md", "one/r.json"], "a snapshot counts too");
}

#[test]
fn a_snapshot_takes_the_place_of_the_same_sources_older_one_and_no_other_file() {
    let mut index = index(&["one"], 1 << 20, None);
    let now = Instant::now();
    place_snapshot(&mut index, 0, "graph/a.md", b"old");
    place(&mut index, 0, record("notes.md", "n", b"record"), now);

    let again = place_snapshot(&mut index, 0, "graph/a.md", b"new");
    let over_record = place_snapshot(&mut index, 0, "notes.md", b"x");

    assert_eq!(written(&again), ["one/graph/a.md"]);
    assert!(written(&over_record).is_empty(), "a record keeps its file");
}

#[test]
fn a_read_makes_a_snapshot_the_most_recently_used() {
    let now = Instant::now();
    let mut index = index(&["memory", "tools"], 8, None);
    place_snapshot(&mut index, 1, "t.json", &[0; 4]);
    place(&mut index, 0, record("a.md", "a", &[0; 4]), now);
    index.read(&file("tools/t.json"), Instant::now());

    let change = place(&mut index, 0, record("b.md", "b", &[0; 4]), now);

    assert_eq!(removed(&change), ["memory/a.md"], "the read snapshot stays");
}

/// An index over the roots `memory` and `tools`, whose files leave after
/// `expiry`, and whose records refresh after `refresh`. `can_get` false makes
/// a source like web search, which cannot fetch a record again.
fn expiring(expiry: Duration, refresh: Option<Duration>, can_get: bool) -> Index {
    let sources: Vec<SourceSpec> = ["memory", "tools"]
        .into_iter()
        .map(|r| {
            let fake = FakeSource::at_root(root(r)).with_expiry_interval(expiry);
            let fake = match refresh {
                Some(refresh) => fake.with_refresh_interval(refresh),
                None => fake,
            };
            let fake = if can_get { fake } else { fake.without_get() };
            SourceSpec::new(root(r), Arc::new(fake), HydrationPlan::default())
        })
        .collect();
    let limits = Limits {
        max_bytes: 1024,
        refresh_interval: None,
        expiry_interval: None,
    };
    let mut index = Index::new(&sources, limits);
    for r in ["memory", "tools"] {
        index.preserve(&mut Change::default(), dir(r));
    }
    index
}

fn expire(index: &mut Index, now: Instant) -> Change {
    let mut change = Change::default();
    index.expire(&mut change, now);
    change
}

#[test]
fn a_record_and_a_snapshot_leave_once_their_expiry_interval_ends_with_no_write_or_read() {
    let now = Instant::now();
    let interval = Duration::from_secs(10);
    let mut index = expiring(interval, None, true);
    place(&mut index, 0, record("a.md", "a", b"a"), now);
    let mut change = Change::default();
    index.insert_snapshot(
        &mut change,
        1,
        &backend("t.json"),
        Arc::from(&b"{}"[..]),
        now,
        WROTE_AT,
    );

    assert!(
        removed(&expire(
            &mut index,
            now + interval - Duration::from_millis(1)
        ))
        .is_empty(),
        "nothing leaves before its interval ends"
    );
    let mut gone = removed(&expire(&mut index, now + interval));
    gone.sort();
    assert_eq!(gone, ["memory/a.md", "tools/t.json"]);
    assert!(!index.holds(&file("memory/a.md")));
    assert!(!index.holds(&file("tools/t.json")));
}

#[test]
fn a_refresh_does_not_extend_the_expiry() {
    let now = Instant::now();
    let interval = Duration::from_secs(10);
    let mut index = expiring(interval, Some(Duration::from_secs(1)), true);
    place(&mut index, 0, record("a.md", "a", b"a"), now);

    let later = now + Duration::from_secs(5);
    assert_eq!(index.take_due_refreshes(later, 16), [key(0, "a")]);
    let mut change = Change::default();
    index.refreshed(
        &mut change,
        &key(0, "a"),
        Arc::from(&b"new"[..]),
        later,
        WROTE_AT,
    );

    assert_eq!(
        removed(&expire(&mut index, now + interval)),
        ["memory/a.md"]
    );
}

#[test]
fn a_write_or_a_read_starts_the_expiry_again() {
    let now = Instant::now();
    let interval = Duration::from_secs(10);
    let mut index = expiring(interval, None, true);
    place(&mut index, 0, record("a.md", "a", b"a"), now);
    place(&mut index, 0, record("b.md", "b", b"b"), now);

    let later = now + Duration::from_secs(5);
    index.read(&file("memory/a.md"), later);
    place(&mut index, 0, record("b.md", "b", b"b"), later);

    assert!(
        removed(&expire(&mut index, now + interval)).is_empty(),
        "the read kept a.md, and the second write kept b.md"
    );
    let mut gone = removed(&expire(&mut index, later + interval));
    gone.sort();
    assert_eq!(gone, ["memory/a.md", "memory/b.md"]);
}

#[test]
fn a_record_of_a_source_that_cannot_get_still_expires() {
    let now = Instant::now();
    let interval = Duration::from_secs(10);
    let mut index = expiring(interval, Some(Duration::from_secs(1)), false);
    place(&mut index, 0, record("a.md", "a", b"a"), now);

    assert!(
        index.take_due_refreshes(now + interval, 16).is_empty(),
        "no fetch can refresh it"
    );
    assert_eq!(
        removed(&expire(&mut index, now + interval)),
        ["memory/a.md"]
    );
}

#[test]
fn the_next_due_time_is_the_first_expiry_when_nothing_refreshes() {
    let now = Instant::now();
    let interval = Duration::from_secs(10);
    let mut index = expiring(interval, None, true);
    assert_eq!(
        index.next_due(now),
        Some(now + interval),
        "a file written now is due no sooner"
    );
    place(&mut index, 0, record("a.md", "a", b"a"), now);
    assert_eq!(
        index.next_due(now + Duration::from_secs(3)),
        Some(now + interval)
    );
}

#[test]
fn a_restored_record_and_snapshot_keep_the_rest_of_their_expiry() {
    let now = Instant::now();
    let wall = SystemTime::now();
    let interval = Duration::from_secs(10);
    let mut index = expiring(interval, None, true);
    let written_at = wall - Duration::from_secs(4);
    let files = vec![
        restored(
            "memory/a.md",
            Kind::Record { id: "a".into() },
            b"a",
            written_at,
        ),
        restored("tools/t.json", Kind::Snapshot, b"{}", written_at),
    ];
    index.restore(&mut Change::default(), Restored { files }, now, wall);

    let left = Duration::from_secs(6);
    assert!(
        removed(&expire(&mut index, now + left - Duration::from_millis(1))).is_empty(),
        "each keeps the six seconds that were left"
    );
    let mut gone = removed(&expire(&mut index, now + left));
    gone.sort();
    assert_eq!(gone, ["memory/a.md", "tools/t.json"]);
}

#[test]
fn a_source_with_no_expiry_of_its_own_takes_the_default() {
    let now = Instant::now();
    let interval = Duration::from_secs(10);
    let sources = [SourceSpec::new(
        root("memory"),
        Arc::new(FakeSource::at_root(root("memory"))),
        HydrationPlan::default(),
    )];
    let limits = Limits {
        max_bytes: 1024,
        refresh_interval: None,
        expiry_interval: Some(interval),
    };
    let mut index = Index::new(&sources, limits);
    place(&mut index, 0, record("a.md", "a", b"a"), now);

    assert_eq!(
        removed(&expire(&mut index, now + interval)),
        ["memory/a.md"]
    );
}

#[test]
fn a_source_with_a_zero_expiry_keeps_its_files_under_a_top_level_expiry() {
    let now = Instant::now();
    let interval = Duration::from_secs(10);
    let sources = [SourceSpec::new(
        root("memory"),
        Arc::new(FakeSource::at_root(root("memory")).with_expiry_interval(Duration::ZERO)),
        HydrationPlan::default(),
    )];
    let limits = Limits {
        max_bytes: 1024,
        refresh_interval: None,
        expiry_interval: Some(interval),
    };
    let mut index = Index::new(&sources, limits);
    place(&mut index, 0, record("a.md", "a", b"a"), now);

    assert!(removed(&expire(&mut index, now + interval * 100)).is_empty());
    assert_eq!(index.next_due(now), None, "nothing ever leaves");
}

fn words(list: &[&str]) -> Words {
    list.iter().map(|word| Arc::<str>::from(*word)).collect()
}

fn words_of<'a>(index: &'a Index, path: &str) -> Vec<&'a str> {
    let path = file(path);
    index
        .recent()
        .find(|recent| *recent.path == path)
        .map(|recent| recent.words.iter().map(|word| &**word).collect())
        .unwrap_or_default()
}

#[test]
fn a_later_search_puts_its_words_first_and_a_file_keeps_twelve() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1_000, None);
    place(&mut index, 0, record("a.md", "a", b"a"), now);
    let path = file("memory/a.md");

    let mut change = Change::default();
    index.add_words(&mut change, &path, &words(&["health", "allergies"]));
    index.add_words(&mut change, &path, &words(&["pet", "allergies"]));
    assert_eq!(
        words_of(&index, "memory/a.md"),
        ["pet", "allergies", "health"]
    );
    assert_eq!(
        change.words.get(&path).map(|words| words.len()),
        Some(3),
        "the change carries the words to the manifest"
    );

    let many: Vec<String> = (0..words::MAX_FILE_WORDS + 3)
        .map(|n| format!("w{n}"))
        .collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    index.add_words(&mut Change::default(), &path, &words(&many));
    let kept = words_of(&index, "memory/a.md");
    assert_eq!(kept.len(), words::MAX_FILE_WORDS);
    assert_eq!(kept.first(), Some(&"w0"));
}

#[test]
fn the_same_words_again_change_nothing_for_the_manifest() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1_000, None);
    place(&mut index, 0, record("a.md", "a", b"a"), now);
    let path = file("memory/a.md");
    index.add_words(&mut Change::default(), &path, &words(&["kafka"]));

    let mut change = Change::default();
    index.add_words(&mut change, &path, &words(&["kafka"]));
    assert!(change.is_empty(), "{change:?}");
}

#[test]
fn a_refetch_of_a_record_keeps_its_words() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1_000, None);
    place(&mut index, 0, record("a.md", "a", b"old"), now);
    index.add_words(
        &mut Change::default(),
        &file("memory/a.md"),
        &words(&["kafka"]),
    );

    place(&mut index, 0, record("a.md", "a", b"new"), now);
    index.refreshed(
        &mut Change::default(),
        &key(0, "a"),
        Arc::from(&b"newer"[..]),
        now,
        WROTE_AT,
    );

    assert_eq!(words_of(&index, "memory/a.md"), ["kafka"]);
}

#[test]
fn the_recent_records_come_last_used_first_and_an_evicted_one_is_gone() {
    let now = Instant::now();
    let mut index = index(&["memory"], 10, None);
    place(&mut index, 0, record("a.md", "a", &[0; 4]), now);
    place(&mut index, 0, record("b.md", "b", &[0; 4]), now);
    index.read(&file("memory/a.md"), now);
    let order: Vec<String> = index
        .recent()
        .map(|recent| recent.path.to_string())
        .collect();
    assert_eq!(order, ["memory/a.md", "memory/b.md"]);

    // `b` is the least recently used, so it leaves for `c`.
    place(&mut index, 0, record("c.md", "c", &[0; 4]), now);
    let order: Vec<String> = index
        .recent()
        .map(|recent| recent.path.to_string())
        .collect();
    assert_eq!(order, ["memory/c.md", "memory/a.md"]);
}

#[test]
fn a_tool_result_is_a_recent_record_with_no_words() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1_000, None);
    place_snapshot(&mut index, 0, "_tools_results/t/out.json", b"{}");
    place(&mut index, 0, record("a.md", "a", b"a"), now);
    let recent: Vec<(String, usize)> = index
        .recent()
        .map(|recent| (recent.path.to_string(), recent.words.len()))
        .collect();
    assert_eq!(
        recent,
        [
            ("memory/a.md".to_string(), 0),
            ("memory/_tools_results/t/out.json".to_string(), 0)
        ]
    );
}

#[test]
fn a_restored_record_keeps_its_words() {
    let now = Instant::now();
    let mut index = index(&["memory"], 1_000, None);
    let mut file = restored(
        "memory/a.md",
        Kind::Record { id: "a".into() },
        b"a",
        SystemTime::now(),
    );
    file.words = words(&["kafka", "retry"]);
    index.restore(
        &mut Change::default(),
        Restored { files: vec![file] },
        now,
        SystemTime::now(),
    );
    assert_eq!(words_of(&index, "memory/a.md"), ["kafka", "retry"]);
}
