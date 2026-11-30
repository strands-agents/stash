//! A fetched page as markdown: the content of the page, without its menus,
//! scripts, and media. A link on the origin of the page is a path.

use std::rc::Rc;

use htmd::element_handler::{HandlerResult, Handlers};
use htmd::options::Options;
use htmd::{Element, HtmlToMarkdown, Node};
use url::{Origin, Position, Url};

/// The deepest element that a page may have. `htmd` walks the tree with
/// recursion, so a deeper page could overflow the stack and stop the daemon.
/// A browser stops at 512.
const MAX_DEPTH: usize = 256;

/// The parts of a page that are not its content: the head and the title of
/// the tab, also a title in the body, scripts, menus, and embedded media.
/// `header`, `footer`, and `form` stay, because an article keeps its title in
/// its `header`, and some sites put the whole page in one `form`.
const SKIPPED_TAGS: [&str; 16] = [
    "head", "title", "script", "style", "noscript", "template", "nav", "aside", "button", "iframe",
    "svg", "canvas", "img", "picture", "video", "audio",
];

/// `html` as markdown. Each link resolves against `base`, the URL that the
/// page came from. A link on the origin `paths_on` is a path, such as
/// `/wiki/Cargo`, and each other link is absolute. A page deeper than
/// [`MAX_DEPTH`] is an error.
pub(crate) fn from_html(
    html: &str,
    base: &Url,
    paths_on: Option<&Origin>,
) -> std::result::Result<String, String> {
    let base = base.clone();
    let paths_on = paths_on.cloned();
    let converter = HtmlToMarkdown::builder()
        .skip_tags(SKIPPED_TAGS.to_vec())
        .options(Options {
            ul_bullet_spacing: 1,
            ol_number_spacing: 1,
            ..Options::default()
        })
        .add_handler(
            vec!["a"],
            move |handlers: &dyn Handlers, element: Element| {
                link(handlers, element, &base, paths_on.as_ref())
            },
        )
        .build();
    let tree = converter
        .html_to_tree(html)
        .map_err(|error| error.to_string())?;
    if deeper_than(&tree, MAX_DEPTH) {
        return Err(format!(
            "the page nests more than {MAX_DEPTH} elements deep"
        ));
    }
    Ok(tidy(&converter.tree_to_markdown(&tree)))
}

/// `markdown` with no space at the end of a line, no padding in a table, no
/// empty list item, and no more than one blank line in a row. A fenced code
/// block stays as it is.
fn tidy(markdown: &str) -> String {
    let mut tidied = String::with_capacity(markdown.len());
    let mut fence = None;
    // The rows of the table above the line.
    let mut rows = 0;
    for line in markdown.lines() {
        let in_fence = fence.is_some();
        fence = fence_after(fence, line);
        if in_fence {
            tidied.push_str(line);
            tidied.push('\n');
            continue;
        }
        let line = line.trim_end();
        let blank = line.is_empty();
        let after_blank = tidied.is_empty() || tidied.ends_with("\n\n");
        if line.trim_start() == "*" || (blank && after_blank) {
            continue;
        }
        let is_row = line.len() > 1 && line.starts_with('|') && line.ends_with('|');
        if blank {
            tidied.push('\n');
        } else if is_row {
            push_table_row(&mut tidied, line, rows == 1);
        } else {
            tidied.push_str(line);
            tidied.push('\n');
        }
        rows = if is_row { rows + 1 } else { 0 };
    }
    tidied.trim_end().to_owned()
}

/// A row of a table with no padding in its cells. htmd writes a `|` in a cell
/// as `&#124;`, so each `|` in the row ends a cell. In the row under the
/// header, a cell of dashes is `---`.
fn push_table_row(tidied: &mut String, row: &str, under_header: bool) {
    let inner = row.strip_prefix('|').and_then(|row| row.strip_suffix('|'));
    let cells: Vec<&str> = inner
        .unwrap_or_default()
        .split('|')
        .map(str::trim)
        .collect();
    let is_separator = under_header
        && cells
            .iter()
            .all(|cell| !cell.is_empty() && cell.bytes().all(|byte| byte == b'-'));
    for cell in cells {
        tidied.push('|');
        if !cell.is_empty() {
            tidied.push(' ');
            tidied.push_str(if is_separator { "---" } else { cell });
        }
        tidied.push(' ');
    }
    tidied.push_str("|\n");
}

/// Whether a node of `root` is more than `limit` levels below it, found with
/// no recursion.
fn deeper_than(root: &Rc<Node>, limit: usize) -> bool {
    let mut pending = vec![(Rc::clone(root), 0)];
    while let Some((node, depth)) = pending.pop() {
        if depth > limit {
            return true;
        }
        let children = node.children.borrow();
        pending.extend(children.iter().map(|child| (Rc::clone(child), depth + 1)));
    }
    false
}

/// A link as `[text](url)`, with no title, and with `(` and `)` in the URL
/// encoded so that they cannot end it. A link around blocks, such as a card of
/// a heading and a paragraph, is its text and then the URL, because link text
/// cannot hold a block. A link with no text, such as one
/// around a skipped image, is dropped. A link to a part of the same page, or
/// to a scheme other than http, keeps only its text. A link to a part of the
/// same page with only a symbol, such as `¶`, is the anchor of a heading, and
/// is dropped.
fn link(
    handlers: &dyn Handlers,
    element: Element,
    base: &Url,
    paths_on: Option<&Origin>,
) -> Option<HandlerResult> {
    let content = handlers.walk_children(element.node).content;
    let text = content.trim();
    if text.is_empty() {
        return Some(String::new().into());
    }
    let href = element
        .attrs
        .iter()
        .find(|attribute| &*attribute.name.local == "href")
        .map(|attribute| attribute.value.trim().to_owned());
    let resolved = href.and_then(|href| base.join(&href).ok());
    let same_page = resolved.as_ref().is_some_and(|url| is_same_page(url, base));
    let target = resolved
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .filter(|_| !same_page);
    let Some(url) = target else {
        let is_symbol = !text.chars().any(char::is_alphanumeric) && !text.contains('`');
        if same_page && is_symbol {
            return Some(String::new().into());
        }
        return Some(text.to_owned().into());
    };
    let url = if paths_on == Some(&url.origin()) {
        &url[Position::BeforePath..]
    } else {
        url.as_str()
    };
    let url = url.replace('(', "%28").replace(')', "%29");
    let is_heading = text.starts_with('#') && text.trim_start_matches('#').starts_with(' ');
    if text.contains('\n') || is_heading {
        return Some(format!("{text}\n\n<{url}>").into());
    }
    Some(format!("[{text}]({url})").into())
}

fn is_same_page(url: &Url, base: &Url) -> bool {
    let without_fragment = |url: &Url| {
        let mut url = url.clone();
        url.set_fragment(None);
        url
    };
    url.fragment().is_some() && without_fragment(url) == without_fragment(base)
}

/// The backticks of the fence that is open after `line`, when `open` is open
/// before it. A fence opens with 3 or more backticks and no backtick after
/// them, so inline code such as ``` ``a`` ``` opens none. A line of at least
/// as many backticks closes it.
fn fence_after(open: Option<usize>, line: &str) -> Option<usize> {
    let line = line.trim();
    let backticks = line.bytes().take_while(|&byte| byte == b'`').count();
    let rest = line.get(backticks..).unwrap_or_default();
    match open {
        Some(open) if backticks >= open && rest.is_empty() => None,
        Some(open) => Some(open),
        None if backticks >= 3 && !rest.contains('`') => Some(backticks),
        None => None,
    }
}

/// The line at the end of a page that is not whole.
const TRUNCATED: &str = "[Page truncated]";

/// `markdown`, cut to `max_bytes`. A page that is cut, or that `cut_short`
/// says was cut before it became markdown, ends with [`TRUNCATED`].
pub(crate) fn capped(markdown: &str, max_bytes: usize, cut_short: bool) -> String {
    if markdown.len() <= max_bytes && !cut_short {
        return markdown.to_owned();
    }
    let (kept, _) = markdown.split_at(markdown.floor_char_boundary(max_bytes));
    let kept = kept.trim_end();
    // A cut inside a fenced code block closes the block, so the marker is text.
    let close = kept
        .lines()
        .fold(None, fence_after)
        .map(|backticks| format!("\n{}", "`".repeat(backticks)))
        .unwrap_or_default();
    format!("{kept}{close}\n\n{TRUNCATED}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn markdown(html: &str) -> String {
        let base = Url::parse("https://example.com/docs/page").unwrap();
        from_html(html, &base, None).unwrap()
    }

    #[test]
    fn a_page_keeps_its_content_without_its_menus_or_scripts() {
        let page = markdown(
            "<html><head><title>Notes | Site</title><script>track()</script>\
             <style>p{}</style></head><body>\
             <nav><a href='/'>Home</a></nav><aside>Related</aside>\
             <main><h1>Release notes</h1><p>Rust <b>1.98</b> shipped.</p></main>\
             </body></html>",
        );

        assert_eq!(page, "# Release notes\n\nRust **1.98** shipped.");
        let article =
            markdown("<article><header><h1>Release notes</h1></header><p>Body.</p></article>");
        assert_eq!(article, "# Release notes\n\nBody.");
        let in_a_form =
            markdown("<body><form id='aspnetForm'><main><p>Body.</p></main></form></body>");
        assert_eq!(in_a_form, "Body.");
        let title_in_body =
            markdown("<!doctype html><html><body><title>T</title><p>x</p></body></html>");
        assert_eq!(title_in_body, "x");
    }

    #[test]
    fn a_page_nested_too_deep_to_convert_is_refused_and_one_at_the_limit_converts() {
        let base = Url::parse("https://example.com/").unwrap();
        let nested = |depth: usize| format!("{}x{}", "<div>".repeat(depth), "</div>".repeat(depth));

        let refused = from_html(&nested(MAX_DEPTH + 10), &base, None).unwrap_err();
        // html, body, and the text node are three more levels below the root.
        let converted = from_html(&nested(MAX_DEPTH - 3), &base, None);

        assert_eq!(
            refused,
            format!("the page nests more than {MAX_DEPTH} elements deep")
        );
        assert_eq!(converted.as_deref(), Ok("x"));
    }

    #[test]
    fn a_page_of_nested_tables_lists_and_links_at_the_limit_converts_on_a_thread_stack() {
        // 8 elements a round, 31 rounds, 4 `div`, and a link: the text of the
        // link is at MAX_DEPTH below the document.
        let open = "<blockquote><ul><li><b><table><tbody><tr><td>";
        let close = "</td></tr></tbody></table></b></li></ul></blockquote>";
        let html = format!(
            "{}<div><div><div><div><a href='/x'>deep</a></div></div></div></div>{}",
            open.repeat(31),
            close.repeat(31)
        );
        let base = Url::parse("https://example.com/").unwrap();
        let tree = HtmlToMarkdown::new().html_to_tree(&html).unwrap();
        assert!(
            deeper_than(&tree, MAX_DEPTH - 1),
            "the page is below the limit"
        );

        // A test thread has the 2 MiB stack that a tokio blocking thread has.
        let converted = from_html(&html, &base, None);

        assert!(converted.unwrap().contains("[deep](https://example.com/x)"));
    }

    #[test]
    fn a_link_around_blocks_is_its_text_then_its_url_and_a_parenthesis_cannot_end_a_url() {
        let card = markdown("<a href='/news/1'><h3>Card</h3><p>Text</p></a>");
        let parens = markdown("<p><a href='/wiki/Rust_(language)'>Rust</a></p>");

        assert_eq!(card, "### Card\n\nText\n\n<https://example.com/news/1>");
        assert_eq!(
            parens,
            "[Rust](https://example.com/wiki/Rust_%28language%29)"
        );
    }

    #[test]
    fn a_link_is_absolute_and_has_no_title() {
        let page = markdown(
            "<p><a href='/api/x' title='The X API'>X</a> and \
             <a href='other#part'>part</a></p>",
        );

        assert_eq!(
            page,
            "[X](https://example.com/api/x) and [part](https://example.com/docs/other#part)"
        );
    }

    #[test]
    fn a_link_on_the_origin_of_the_page_is_a_path_and_a_link_elsewhere_is_absolute() {
        let base = Url::parse("https://example.com/docs/page").unwrap();
        let html = "<p><a href='other?q=1#part'>Other</a> \
                    <a href='http://example.com/plain'>Plain</a> \
                    <a href='https://docs.example.com/x'>Docs</a></p>\
                    <a href='/news/1'><h3>Card</h3></a>";

        let page = from_html(html, &base, Some(&base.origin())).unwrap();

        assert_eq!(
            page,
            "[Other](/docs/other?q=1#part) [Plain](http://example.com/plain) \
             [Docs](https://docs.example.com/x)\n\n### Card\n\n</news/1>"
        );
    }

    #[test]
    fn a_link_with_no_text_is_dropped_and_one_to_the_same_page_keeps_its_text() {
        let page = markdown(
            "<h2><a href='#usage'>Usage</a></h2>\
             <p><a href='/logo'><img src='logo.png'></a>\
             <a href='javascript:void(0)'>Menu</a></p>",
        );

        assert_eq!(page, "## Usage\n\nMenu");
    }

    #[test]
    fn a_list_has_one_space_after_each_marker() {
        let page = markdown("<ul><li>one</li></ul><ol><li>first</li></ol>");

        assert_eq!(page, "* one\n\n1. first");
    }

    #[test]
    fn a_link_to_a_part_of_the_page_with_only_a_symbol_is_dropped() {
        let page = markdown(
            "<h2>Usage<a class='headerlink' href='#usage'>¶</a></h2>\
             <h3><a href='#ex'>§</a>Examples</h3>\
             <p><a href='#add'><code>+</code></a> adds. <a href='mailto:a@b.c'>✉</a></p>",
        );

        assert_eq!(page, "## Usage\n\n### Examples\n\n`+` adds. ✉");
    }

    #[test]
    fn a_link_around_a_heading_is_the_heading_then_its_url() {
        let page = markdown("<a href='/topics/1'><h2>More on Rust</h2></a>");
        let hashtag = markdown("<p><a href='/tags/rust'>#rust</a></p>");

        assert_eq!(page, "## More on Rust\n\n<https://example.com/topics/1>");
        assert_eq!(hashtag, "[#rust](https://example.com/tags/rust)");
    }

    #[test]
    fn a_page_has_no_trailing_spaces_empty_list_items_or_runs_of_blank_lines() {
        let page = markdown(
            "<p>July 2023<br><br>  <br>The first step.<br>Next.</p>\
             <ul><li></li><li>one</li><li> </li></ul><div>&nbsp;</div><div>&nbsp;</div><p>end</p>",
        );

        assert_eq!(page, "July 2023\n\nThe first step.\nNext.\n\n* one\n\nend");
    }

    #[test]
    fn a_code_block_keeps_its_spaces_and_blank_lines_and_the_page_after_it_is_tidied() {
        let page = markdown("<pre><code>```\nx  \n\n\n```</code></pre><p>a<br><br><br>b</p>");
        let after_inline_code = markdown(
            "<p><code>``a``</code> lead</p><pre><code>x  \n\n\n* \n|a|b|\ny</code></pre>\
             <p>a<br><br><br>b</p>",
        );

        assert_eq!(page, "````\n```\nx  \n\n\n```\n````\n\na\n\nb");
        assert_eq!(
            after_inline_code,
            "``` ``a`` ``` lead\n\n```\nx  \n\n\n* \n|a|b|\ny\n```\n\na\n\nb"
        );
    }

    #[test]
    fn a_table_has_no_padding_to_align_its_columns() {
        let page = markdown(
            "<table><tr><th>Country or territory</th><th>Pop</th></tr>\
             <tr><td>World</td><td>8,021,407,192</td></tr>\
             <tr><td>a | b</td><td></td></tr><tr><td>-</td><td>--</td></tr></table>",
        );

        assert_eq!(
            page,
            "| Country or territory | Pop |\n| --- | --- |\n| World | 8,021,407,192 |\n\
             | a &#124; b | |\n| - | -- |"
        );
    }

    #[test]
    fn a_page_cut_inside_a_code_block_closes_the_block_before_the_marker() {
        let cut = capped("intro\n\n```\nlet a = 1;\nlet b = 2;\n```", 22, false);
        let long_fence = capped("````\n```\nx\n```\n````", 10, false);

        assert_eq!(cut, "intro\n\n```\nlet a = 1;\n```\n\n[Page truncated]");
        assert_eq!(long_fence, "````\n```\nx\n````\n\n[Page truncated]");
    }

    #[test]
    fn a_long_page_is_cut_on_a_character_boundary_and_says_that_it_is_truncated() {
        assert_eq!(capped("ééé", 5, false), "éé\n\n[Page truncated]");
        assert_eq!(capped("short", 5, false), "short");
        assert_eq!(capped("short", 5, true), "short\n\n[Page truncated]");
    }
}
