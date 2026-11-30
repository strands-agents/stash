"""A plugin that serves the Markdown files of one folder, and writes each
session that it ingests to a file in `sessions/` of that folder.

    [sources.notes]
    kind = "plugin"
    plugin   = "notes"
    command  = ["python3", "examples/notes.py"]
    settings = { root = "~/notes" }
    write    = true
"""

from datetime import datetime, timezone
from pathlib import Path

from stash_plugin import Failure, Plugin, Record

plugin = Plugin("notes", description="The Markdown files of one folder.")


@plugin.initialize
def start(settings, env):
    if "root" not in settings:
        raise Failure.validation("set settings.root")
    root = Path(settings["root"]).expanduser().resolve()
    if not root.is_dir():
        raise Failure.validation(f"{root} is not a folder")
    return root


def folder_of(root, path):
    folder = path.relative_to(root).parent.as_posix()
    return "" if folder == "." else folder


def within(folder, scope):
    """Whether a note in ``folder`` is in ``scope``: ``{"exact": dir}``,
    ``{"subtree": dir}``, or ``None`` for each note."""
    if not scope:
        return True
    if "exact" in scope:
        return folder == scope["exact"]
    top = scope["subtree"]
    return not top or folder == top or folder.startswith(top + "/")


def notes(root, scope=None):
    return sorted(
        path for path in root.rglob("*.md")
        if path.is_file() and within(folder_of(root, path), scope)
    )


def read(root, path):
    relative = path.relative_to(root)
    return Record(
        id=relative.as_posix(),
        dir=folder_of(root, path),
        name=path.name,
        body=path.read_text(errors="replace"),
        created_at=datetime.fromtimestamp(path.stat().st_mtime, timezone.utc),
    )


# Each function takes `scope`, and none takes `filters`, so the SDK refuses a
# request with filters for this plugin.
@plugin.list
def list_notes(root, cursor, limit, scope=None):
    paths = notes(root, scope)
    first = int(cursor or 0)
    end = first + (limit or 50)
    return [read(root, path) for path in paths[first:end]], (str(end) if end < len(paths) else None)


@plugin.get
def get_note(root, id):
    path = (root / id).resolve()
    if root not in path.parents or not path.is_file():
        raise Failure.not_found(id)
    return read(root, path)


@plugin.search
def search(root, query, limit, scope=None):
    words = query.lower().split()
    hits = []
    for path in notes(root, scope):
        text = path.read_text(errors="replace").lower()
        score = sum(text.count(word) for word in words)
        if score:
            hits.append((read(root, path), score))
    hits.sort(key=lambda hit: -hit[1])
    return hits[:limit]


@plugin.ingest
def ingest(root, token, session, turns):
    folder = root / "sessions"
    folder.mkdir(exist_ok=True)
    # The same batch has the same token, so a retry writes the same file.
    path = folder / f"{session}-{token[:16]}.md"
    path.write_text("\n\n".join(f"**{t['role']}** ({t['at']}): {t['text']}" for t in turns))
    return path.relative_to(root).as_posix()


if __name__ == "__main__":
    plugin.run()
