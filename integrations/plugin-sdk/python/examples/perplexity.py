"""A plugin that searches the web with the Perplexity Search API.

    [sources.web]
    kind = "plugin"
    plugin   = "perplexity"
    command  = ["python3", "examples/perplexity.py"]
    settings = { domains = ["docs.rs"], recency = "month" }

    [sources.web.env]
    PERPLEXITY_API_KEY = { file = "/home/me/.config/stash/perplexity-key" }

The settings are optional: `domains`, `recency` (`hour`, `day`, `week`,
`month`, or `year`), `country` (for example `US`), `search_type` (`web` or
`fast`), and `max_tokens_per_page`.
"""

import hashlib
import json
import socket
import urllib.error
import urllib.request
from datetime import datetime, timezone

from stash_plugin import Failure, Plugin, Record

URL = "https://api.perplexity.ai/search"

OPTIONS = {
    "domains": "search_domain_filter",
    "recency": "search_recency_filter",
    "country": "country",
    "search_type": "search_type",
    "max_tokens_per_page": "max_tokens_per_page",
}

# Perplexity gives at most 20 results for a web search.
MAX_RESULTS = 20

# Less than the 30 seconds that Stash waits, so that a slow search fails with
# a reason.
TIMEOUT_SECONDS = 20

# The preview that `stash search` lists for each result. The whole snippet is in
# the file, so a short preview lets the listing show every result and lets the
# agent read only the files that it wants. A listing has 20000 characters for
# each of its previews together, so this size gives a listing of 20 results.
PREVIEW_CHARS = 1000

plugin = Plugin("perplexity", description="The web, through the Perplexity Search API.")


@plugin.initialize
def start(settings, env):
    unknown = sorted(set(settings) - set(OPTIONS))
    if unknown:
        raise Failure.validation(f"unknown settings: {', '.join(unknown)}")
    key = env.get("PERPLEXITY_API_KEY", "").strip()
    if not key:
        raise Failure.validation("set env.PERPLEXITY_API_KEY")
    return key, {OPTIONS[name]: value for name, value in settings.items()}


# The function takes no `scope` or `filters`, so the SDK refuses a search of a
# folder, or with a filter, as `unsupported`.
@plugin.search
def search(state, query, limit):
    key, options = state
    body = {"query": query, "max_results": min(limit, MAX_RESULTS), **options}
    request = urllib.request.Request(URL, data=json.dumps(body).encode(), headers={
        "Authorization": f"Bearer {key}",
        "Content-Type": "application/json",
        "User-Agent": "stash-source-perplexity",
    })
    try:
        with urllib.request.urlopen(request, timeout=TIMEOUT_SECONDS) as answer:
            results = json.load(answer)["results"]
            found = datetime.now(timezone.utc)
            return [to_record(result, found) for result in results if result.get("url")]
    except urllib.error.HTTPError as error:
        raise failure(error.code, error.read(500).decode(errors="replace")) from None
    except urllib.error.URLError as error:
        if isinstance(error.reason, socket.timeout):
            raise Failure.timeout(f"Perplexity did not answer: {error.reason}") from None
        raise Failure.unavailable(f"cannot reach Perplexity: {error.reason}") from None
    except socket.timeout as error:
        raise Failure.timeout(f"Perplexity did not answer: {error}") from None
    except (ValueError, KeyError, TypeError, AttributeError) as error:
        raise Failure.malformed(f"Perplexity answered with no results: {error}") from None


def to_record(result, found):
    # The same passage of the same page has the same id in each search.
    url = result["url"]
    snippet = result.get("snippet") or ""
    title = result.get("title") or url
    lines = [title, "", snippet, "", f"Source: {url}"]
    if result.get("date"):
        lines.append(f"Published: {result['date']}")
    # The plugin template writes the body as it is, so end the file with a newline.
    lines.append("")
    return Record(
        id=hashlib.sha256(f"{url}\0{snippet}".encode()).hexdigest()[:32],
        body="\n".join(lines),
        preview=teaser(snippet),
        created_at=found,
    )


def teaser(snippet):
    if len(snippet) <= PREVIEW_CHARS:
        return snippet
    return snippet[:PREVIEW_CHARS].rsplit(" ", 1)[0] + "\u2026"


def failure(status, detail):
    message = f"Perplexity answered HTTP {status}: {detail}"
    if status in (401, 403):
        return Failure.access_denied(message)
    if status == 429:
        return Failure.throttled(message)
    if status in (400, 422):
        return Failure.validation(message)
    if status >= 500:
        return Failure.unavailable(message)
    return Failure.other(message)


if __name__ == "__main__":
    plugin.run()
