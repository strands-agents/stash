//! The files that Stash makes for a mount: the `_sources/<name>.md` page
//! of each source, the `_tools` schema file of each tool that a source can
//! call, and the page of each source that did not start.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use stash_backend::{AnySource, Capability, MountRoot, ToolEntry};
use stash_path::StashFilePath;

use crate::sources::{FailedSource, Started};

/// The `_sources/<name>.md` file of one source. Each input is fixed once the
/// source starts, its tool list included, so it is rendered once.
pub(crate) struct SourcePage {
    file: StashFilePath,
    mount_point: PathBuf,
    name: String,
    description: String,
    kind: &'static str,
    root: MountRoot,
    running: Arc<dyn AnySource>,
}

impl SourcePage {
    pub(crate) fn of(mount_point: &Path, source: &Started) -> Result<Self, String> {
        let root = &source.spec.root;
        let file = format!("_sources/{}.md", source.name);
        Ok(SourcePage {
            file: StashFilePath::parse(&file)
                .map_err(|error| format!("invalid synthesized path {file:?}: {error}"))?,
            mount_point: mount_point.to_path_buf(),
            name: source.name.to_string(),
            description: source.description.clone(),
            kind: source.kind,
            root: root.clone(),
            running: Arc::clone(&source.spec.source),
        })
    }

    pub(crate) fn file(self) -> (StashFilePath, Vec<u8>) {
        let bytes = self.render().into_bytes();
        (self.file, bytes)
    }

    /// The page, with the tools and the access lines of only what the source
    /// can do.
    fn render(&self) -> String {
        let SourcePage {
            mount_point,
            name,
            description,
            kind,
            root,
            running,
            ..
        } = self;
        let tools = running.tools();
        // A Gateway source keeps the tool of its search out of `tools`, so a
        // source that searches and has no other tool says nothing of tools.
        let searches_only = running.can(Capability::Search) && tools.is_empty();
        let facts = running.source_description();
        let context = stash_prompts::context! {
            name,
            description,
            kind => *kind,
            root => root.to_string(),
            mount_point => mount_point.display().to_string(),
            facts => facts.as_deref().map(|facts| facts.strip_suffix('\n').unwrap_or(facts)),
            show_tools => running.can(Capability::Invoke) && !searches_only,
            tools => tools.iter().map(tool_line).collect::<Vec<_>>(),
            can_list => running.can(Capability::List),
            can_search => running.can(Capability::Search),
        };
        // Each section ends with a blank line for the next one, so a page
        // with no `## Access` ends with one too many.
        let page = stash_prompts::render(stash_prompts::SOURCE_PAGE, context);
        page.map(|page| format!("{}\n", page.trim_end_matches('\n')))
            .unwrap_or_else(|error| {
                tracing::error!("the source page of {name} did not render: {error}");
                String::new()
            })
    }
}

/// The names that the source page shows for `tool`. A name that is not a safe
/// file name has another file, so the page names it.
fn tool_line(tool: &ToolEntry) -> stash_prompts::Value {
    stash_prompts::context! {
        name => &tool.name,
        arguments => &tool.arguments,
        description => &tool.description,
        file => (tool.stem != tool.name).then(|| tool.schema_file()),
    }
}

/// The `_sources` page of each source that did not start. It says so, and why,
/// so an agent does not read the missing source as empty.
pub(crate) fn failed_pages_of(failed: &[FailedSource]) -> Vec<(StashFilePath, Vec<u8>)> {
    failed
        .iter()
        .filter_map(|source| {
            let path = format!("_sources/{}.md", source.name);
            let context = stash_prompts::context! {
                name => source.name.to_string(),
                kind => source.kind,
                reason => stash_backend::shown::error(&source.reason),
            };
            let page = stash_prompts::render(stash_prompts::FAILED_SOURCE_PAGE, context)
                .inspect_err(|error| tracing::warn!("skipping source page {path:?}: {error}"))
                .ok()?;
            match StashFilePath::parse(&path) {
                Ok(path) => Some((path, page.into_bytes())),
                Err(error) => {
                    tracing::warn!("skipping source page {path:?}: {error}");
                    None
                }
            }
        })
        .collect()
}

/// The schema file of each tool of each started source, at its path in the
/// mount tree. A path that cannot be a path is skipped with a warning, because a
/// name comes from the server and one bad name must not fail the mount.
pub(crate) fn tool_files_of(started: &[Started]) -> Vec<(StashFilePath, Vec<u8>)> {
    let mut files = Vec::new();
    for source in started {
        for tool in source.spec.source.tools() {
            let path = format!("{}/{}", source.spec.root, tool.schema_file());
            match StashFilePath::parse(&path) {
                Ok(path) => files.push((path, tool.schema.clone())),
                Err(error) => tracing::warn!("skipping file {path:?}: {error}"),
            }
        }
    }
    files
}

/// The `_sources` page of each started source: what it is, and how to reach
/// it.
pub(crate) fn source_pages_of(
    started: &[Started],
    mount_point: &Path,
) -> Result<Vec<(StashFilePath, Vec<u8>)>, String> {
    started
        .iter()
        .map(|source| SourcePage::of(mount_point, source).map(SourcePage::file))
        .collect()
}

#[cfg(test)]
mod tests {

    /// A running source that can call `0`.
    struct WithTools(Vec<stash_backend::ToolEntry>);

    #[async_trait::async_trait]
    impl stash_backend::AnySource for WithTools {
        fn can(&self, capability: stash_backend::Capability) -> bool {
            capability == stash_backend::Capability::Invoke
        }

        fn tools(&self) -> &[stash_backend::ToolEntry] {
            &self.0
        }
    }

    /// A running source that can search and call `0`.
    struct WithToolsAndSearch(Vec<stash_backend::ToolEntry>);

    #[async_trait::async_trait]
    impl stash_backend::AnySource for WithToolsAndSearch {
        fn can(&self, capability: stash_backend::Capability) -> bool {
            matches!(
                capability,
                stash_backend::Capability::Invoke | stash_backend::Capability::Search
            )
        }

        fn tools(&self) -> &[stash_backend::ToolEntry] {
            &self.0
        }
    }

    fn tool(
        name: &str,
        arguments: &str,
        description: Option<&str>,
        file: &str,
    ) -> stash_backend::ToolEntry {
        stash_backend::ToolEntry {
            name: name.to_string(),
            description: description.map(str::to_string),
            arguments: arguments.to_string(),
            stem: file.to_string(),
            schema: b"{}".to_vec(),
            read_only: false,
        }
    }

    #[test]
    fn a_source_that_did_not_start_has_a_page_that_says_so_and_why() {
        let failed = [FailedSource {
            name: PathSegment::new("web").unwrap(),
            kind: "gateway.web-search",
            reason: "web: target not listed".to_string(),
        }];

        let pages = failed_pages_of(&failed);

        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0].0.to_string(), "_sources/web.md");
        let text = String::from_utf8(pages[0].1.clone()).unwrap();
        assert!(text.contains("Status: failed."), "{text}");
        assert!(text.contains("Reason: web: target not listed"), "{text}");
    }

    #[test]
    fn the_page_of_a_source_that_did_not_start_gives_at_most_200_characters_of_why() {
        let reason = format!("web: {}", "x".repeat(5000));
        let failed = [FailedSource {
            name: PathSegment::new("web").unwrap(),
            kind: "gateway.web-search",
            reason,
        }];

        let pages = failed_pages_of(&failed);

        let text = String::from_utf8(pages[0].1.clone()).unwrap();
        let line = text
            .lines()
            .find(|line| line.starts_with("Reason: "))
            .unwrap();
        assert_eq!(line.chars().count(), "Reason: ".len() + 201, "{line}");
        assert!(line.ends_with('…'), "{line}");
    }

    #[test]
    fn a_tool_file_sits_under_its_source_root() {
        let root = crate::sources::root("gateway.web-search", &PathSegment::new("web").unwrap());
        let started = vec![Started {
            name: PathSegment::new("web").unwrap(),
            description: String::new(),
            kind: "gateway.web-search",
            spec: stash_core::SourceSpec::new(
                root,
                Arc::new(WithTools(vec![tool("Search", "", None, "Search")])),
                stash_backend::HydrationPlan::default(),
            ),
            files: Vec::new(),
        }];

        let files = tool_files_of(&started);

        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].0.to_string(),
            "gateway/web-search/web/_tools/Search.json"
        );
        assert_eq!(files[0].1, b"{}");
    }

    use super::*;
    use stash_backend::Capability::{List, Search};
    use stash_backend::PathSegment;

    fn page(name: &str, kind: &'static str, running: Can) -> SourcePage {
        SourcePage {
            file: StashFilePath::parse("_sources/x.md").unwrap(),
            mount_point: PathBuf::from("/tmp/stash"),
            name: name.to_string(),
            description: "Team memory".to_string(),
            kind,
            root: crate::sources::root(kind, &PathSegment::new(name).unwrap()),
            running: Arc::new(running),
        }
    }

    #[test]
    fn a_listable_source_says_its_files_and_its_search_path_in_plain_words() {
        let rendered = page(
            "team",
            "agentcore-memory",
            Can(&[List, Search], Some("ARN: arn:x\n")),
        )
        .render();
        assert_eq!(
            rendered,
            "# team\n\nTeam memory\n\n\
             Type: agentcore-memory\nPath: /agentcore-memory/team/\nARN: arn:x\n\n\
             ## Access\n\n\
             Files: browse and grep them at /tmp/stash/agentcore-memory/team/\n\
             Search: supported. Search path: '/agentcore-memory/team/*'. It fetches more from the source into the files. Use it when the files do not hold enough.\n"
        );
    }

    #[test]
    fn a_search_only_source_is_query_driven_and_offers_only_search() {
        let web = |can| page("web", "gateway.web-search", Can(can, None)).render();
        let search_only = web(&[Search]);
        assert!(search_only.contains("Query-driven: this source is empty until you search it.\n"));
        assert!(!search_only.contains("Files:"), "{search_only}");
        assert!(
            search_only.contains("Search path: '/gateway/web-search/web/*'"),
            "{search_only}"
        );

        let nothing = web(&[]);
        assert!(
            nothing.ends_with("Type: gateway.web-search\nPath: /gateway/web-search/web/\n"),
            "a source that can do nothing offers nothing, and no access section: {nothing}"
        );
    }

    #[test]
    fn a_source_page_is_named_by_its_source_not_its_root() {
        let name = PathSegment::new("team").unwrap();
        let nested = MountRoot::under(
            stash_backend::StashDirPath::parse("agentcore-memory").unwrap(),
            name.clone(),
        );
        let started = Started {
            name,
            description: String::new(),
            kind: "agentcore-memory",
            spec: stash_core::SourceSpec::new(
                nested,
                Arc::new(Can(&[], None)),
                stash_backend::HydrationPlan::default(),
            ),
            files: Vec::new(),
        };
        let page = SourcePage::of(Path::new("/tmp/stash"), &started).unwrap();
        assert_eq!(page.file.to_string(), "_sources/team.md");
    }

    #[test]
    fn a_source_with_tools_says_where_their_results_are_and_to_call_one_only_when_needed() {
        let mut page = page("web", "gateway.web-search", Can(&[], None));
        page.running = Arc::new(WithTools(vec![tool("Search", "", None, "Search")]));
        let rendered = page.render();

        assert!(
            rendered.contains(
                "Files: the saved results of its tools are at /tmp/stash/gateway/web-search/web/\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("Tools: listed above. Call one only when the task needs it.\n"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("stash tool"),
            "no syntax on the page: {rendered}"
        );
        assert!(
            !rendered.contains("Query-driven"),
            "a source that cannot search is not filled by a search: {rendered}"
        );
    }

    #[test]
    fn a_source_that_searches_and_has_tools_says_to_prefer_search() {
        let mut page = page("kb", "gateway.knowledge-base", Can(&[Search], None));
        page.running = Arc::new(WithToolsAndSearch(vec![tool(
            "Retrieve", "", None, "Retrieve",
        )]));
        let rendered = page.render();

        assert!(
            rendered.contains(
                "Search: supported. Search path: '/gateway/knowledge-base/kb/*'. \
                 It fetches more from the source into the files. \
                 Use it when the files do not hold enough. \
                 Prefer it to a tool of this source that does the same job.\n"
            ),
            "{rendered}"
        );
        assert!(!rendered.contains("Results:"), "{rendered}");
    }

    #[test]
    fn each_tool_has_a_line_with_its_required_arguments_and_a_file_that_is_not_its_name() {
        let mut page = page("web", "gateway.web-search", Can(&[], None));
        page.running = Arc::new(WithTools(vec![
            tool(
                "search_issues",
                "q*, +1 optional",
                Some("Find issues."),
                "search_issues",
            ),
            tool("github/search", "", None, "github_search"),
        ]));
        let rendered = page.render();

        assert!(
            rendered.contains(
                "Path: /gateway/web-search/web/\n\n\
                 Tools, with their required arguments. Before the first call of a tool with optional arguments, read its schema.\n\
                 - search_issues(q*, +1 optional) — Find issues.\n\
                 - github/search() (_tools/github_search.json)\n\n\
                 ## Access\n"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn a_source_that_can_call_tools_and_listed_none_says_so() {
        let mut page = page("web", "gateway.web-search", Can(&[], None));
        page.running = Arc::new(WithTools(Vec::new()));
        let rendered = page.render();

        assert!(
            rendered.contains(
                "The source listed no tools when the mount started. A tool that it adds later shows only after the mount starts again.\n"
            ),
            "{rendered}"
        );
        assert!(!rendered.contains("Tools: listed above"), "{rendered}");
        assert!(!rendered.contains("## Access"), "{rendered}");
    }

    #[test]
    fn a_source_that_searches_and_has_no_other_tool_says_nothing_of_tools() {
        let mut page = page("web", "gateway.web-search", Can(&[], None));
        page.running = Arc::new(WithToolsAndSearch(Vec::new()));
        let rendered = page.render();

        assert!(!rendered.contains("listed no tools"), "{rendered}");
        assert!(!rendered.contains("Tools"), "{rendered}");
        assert!(rendered.contains("Search: supported."), "{rendered}");
    }

    /// A running source that can do `0` and describes itself as `1`.
    struct Can(&'static [Capability], Option<&'static str>);

    #[async_trait::async_trait]
    impl AnySource for Can {
        fn can(&self, capability: Capability) -> bool {
            self.0.contains(&capability)
        }

        fn source_description(&self) -> Option<String> {
            self.1.map(str::to_string)
        }
    }
}
