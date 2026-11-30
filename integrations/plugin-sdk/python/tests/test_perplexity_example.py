import importlib.util
import io
import json
import socket
import sys
import unittest
import urllib.error
from pathlib import Path
from unittest import mock

PACKAGE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PACKAGE / "src"))

KEY = {"PERPLEXITY_API_KEY": "pplx-test"}


def load():
    """A new copy of the example, so that each test starts its own plugin."""
    spec = importlib.util.spec_from_file_location("perplexity", PACKAGE / "examples" / "perplexity.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def request(method, params, id):
    return json.dumps({"jsonrpc": "2.0", "id": id, "method": method, "params": params})


def hello(settings=None):
    return request("initialize", {"protocol_version": 1, "settings": settings or {}}, id=1)


def search(query="rust async", limit=5, id=2, **narrowing):
    return request("search", {"query": query, "limit": limit, **narrowing}, id=id)


class Answer(io.BytesIO):
    """What `urlopen` gives: a body, as a context manager."""

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()


def results(*items):
    return Answer(json.dumps({"id": "r-1", "results": list(items)}).encode())


def http_error(status, detail="refused"):
    return urllib.error.HTTPError("https://api.perplexity.ai/search", status, "", {}, io.BytesIO(detail.encode()))


PAGE = {"title": "Async in Rust", "url": "https://docs.rs/tokio", "snippet": "Tokio is a runtime.",
        "date": "2026-10-01", "last_updated": "2026-11-01"}


class PerplexityExampleTest(unittest.TestCase):
    def answer(self, module, *lines, env=KEY, answers=()):
        """The answers of the plugin to `lines`, and each request that it sent."""
        sent = []
        replies = iter(answers)

        def urlopen(request, timeout):
            sent.append((request, timeout))
            reply = next(replies)
            if isinstance(reply, BaseException):
                raise reply
            return reply

        out = io.StringIO()
        with mock.patch.dict("os.environ", env, clear=True), \
                mock.patch.object(module.urllib.request, "urlopen", urlopen):
            module.plugin.serve(list(lines), out)
        answered = [json.loads(line) for line in out.getvalue().splitlines()]
        return sorted(answered, key=lambda answer: answer["id"]), sent

    def test_a_search_sends_the_query_the_capped_limit_and_each_setting_with_the_key(self):
        settings = {"domains": ["docs.rs"], "recency": "month", "country": "US"}

        (_, found), [(sent, timeout)] = self.answer(
            load(), hello(settings), search(limit=50), answers=[results()])

        self.assertEqual(found["result"], {"results": []})
        self.assertEqual(sent.full_url, "https://api.perplexity.ai/search")
        self.assertEqual(sent.get_header("Authorization"), "Bearer pplx-test")
        self.assertEqual(json.loads(sent.data), {
            "query": "rust async", "max_results": 20, "search_domain_filter": ["docs.rs"],
            "search_recency_filter": "month", "country": "US"})
        self.assertLess(timeout, 30)

    def test_each_result_with_a_url_is_a_record_with_the_same_id_in_each_search(self):
        no_url = {"title": "No page", "snippet": "lost"}
        same_page = {**PAGE, "snippet": "Tokio has timers."}

        (_, first, again), _ = self.answer(
            load(), hello(), search(id=2), search(id=3),
            answers=[results(PAGE, no_url, same_page), results(PAGE)])

        hit, other_passage = first["result"]["results"]
        record = hit["record"]
        self.assertNotIn("name", record)
        self.assertEqual(record["body"], "Async in Rust\n\nTokio is a runtime.\n\n"
                                         "Source: https://docs.rs/tokio\nPublished: 2026-10-01\n")
        self.assertEqual(record["preview"], "Tokio is a runtime.")
        self.assertIn("created_at", record)
        self.assertNotIn("score", hit)
        self.assertEqual(again["result"]["results"][0]["record"]["id"], record["id"])
        self.assertNotEqual(other_passage["record"]["id"], record["id"])

    def test_the_preview_is_a_teaser_and_the_body_keeps_the_whole_snippet(self):
        long_snippet = "word " * 1000

        (_, found), _ = self.answer(
            load(), hello(), search(), answers=[results({**PAGE, "snippet": long_snippet})])

        record = found["result"]["results"][0]["record"]
        self.assertLessEqual(len(record["preview"]), 1001)
        self.assertGreater(len(record["preview"]), 900)
        self.assertTrue(record["preview"].endswith("\u2026"), record["preview"])
        self.assertIn(long_snippet.strip(), record["body"])

    def test_an_unknown_setting_or_a_missing_key_fails_the_handshake(self):
        [typo], _ = self.answer(load(), hello({"domain": ["docs.rs"]}))
        [no_key], _ = self.answer(load(), hello(), env={})

        self.assertEqual(typo["error"]["data"], {"kind": "validation"})
        self.assertIn("domain", typo["error"]["message"])
        self.assertEqual(no_key["error"]["data"], {"kind": "validation"})
        self.assertIn("PERPLEXITY_API_KEY", no_key["error"]["message"])

    def test_a_folder_or_a_filter_is_unsupported_and_nothing_is_sent(self):
        filters = [{"key": "createdAt", "op": "gte", "value": {"datetime": "2026-10-14T00:00:00Z"}}]

        (_, folder, filtered), sent = self.answer(
            load(), hello(), search(id=2, scope={"subtree": "news"}), search(id=3, filters=filters))

        self.assertEqual(folder["error"]["data"], {"kind": "unsupported"})
        self.assertEqual(filtered["error"]["data"], {"kind": "unsupported"})
        self.assertEqual(sent, [])

    def test_each_failure_of_the_api_has_the_kind_that_stash_acts_on(self):
        cases = [
            (http_error(401), "access_denied"),
            (http_error(403), "access_denied"),
            (http_error(429), "throttled"),
            (http_error(400), "validation"),
            (http_error(422), "validation"),
            (http_error(503), "unavailable"),
            (http_error(402), "other"),
            (urllib.error.URLError(socket.timeout("timed out")), "timeout"),
            (socket.timeout("timed out"), "timeout"),
            (urllib.error.URLError(ConnectionRefusedError()), "unavailable"),
            (Answer(b"<html>"), "malformed"),
            (Answer(b'{"results": null}'), "malformed"),
            (Answer(b'{"results": ["x"]}'), "malformed"),
        ]
        for reply, kind in cases:
            with self.subTest(kind=kind, reply=repr(reply)):
                (_, failed), _ = self.answer(load(), hello(), search(), answers=[reply])

                self.assertEqual(failed["error"]["data"], {"kind": kind})

    def test_an_http_failure_names_the_status_and_the_detail_of_the_api(self):
        (_, refused), _ = self.answer(load(), hello(), search(), answers=[http_error(401, "bad key")])

        self.assertEqual(refused["error"]["message"], "Perplexity answered HTTP 401: bad key")


if __name__ == "__main__":
    unittest.main()
