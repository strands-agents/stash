import io
import json
import sys
import threading
import unittest
from datetime import datetime
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))

from stash_plugin import Failure, Plugin, Record  # noqa: E402


def request(method, params=None, id=1):
    message = {"jsonrpc": "2.0", "id": id, "method": method}
    if params is not None:
        message["params"] = params
    return json.dumps(message)


HELLO = request("initialize", {"protocol_version": 1, "settings": {"user": "alice"}})


def notes():
    plugin = Plugin("notes", description="Notes of a test.")
    seen = {}

    @plugin.initialize
    def start(settings, env):
        seen["env"] = env
        if "user" not in settings:
            raise Failure.validation("set settings.user")
        return settings["user"]

    @plugin.list
    def list_notes(user, cursor, limit):
        if cursor is None:
            return [Record(id="a", body=f"for {user}")], "2"
        return [Record(id="b", body="last")], None

    @plugin.get
    def get(user, id):
        if id == "missing":
            raise Failure.not_found("no such note")
        if id == "broken":
            raise RuntimeError("the store broke")
        print("a print does not reach stdout")
        return Record(
            id=id, body="text", dir="/team/", name="deploy.md", preview="Deploy it.",
            created_at=datetime(2026, 10, 14, 9, 0), updated_at="2026-10-15T00:00:00Z",
        )

    @plugin.search
    def search(user, query, limit):
        return [(Record(id="best", body=query), 0.5), Record(id="next", body=query)][:limit]

    @plugin.ingest
    def ingest(user, token, session, turns):
        seen["turns"] = turns
        return None

    return plugin, seen


class PluginTest(unittest.TestCase):
    def answer(self, plugin, *lines):
        out = io.StringIO()
        plugin.serve([HELLO, *lines], out)
        # Requests run at the same time, so the answers come in any order.
        answers = [json.loads(line) for line in out.getvalue().splitlines()]
        return sorted(answers, key=lambda answer: (answer["id"] is None, answer["id"] or 0))

    def test_the_handshake_declares_each_method_that_has_a_function(self):
        plugin = Plugin("reader")
        plugin.get(lambda state, id: Record(id=id, body=""))

        [hello] = self.answer(plugin)

        self.assertEqual(hello["result"], {"protocol_version": 1, "capabilities": ["get"]})

    def test_a_plan_is_declared_and_gets_the_replays(self):
        plugin = Plugin("reader")
        planned = {"steps": [{"search": {"query": "deploy", "limit": 3}}]}
        plugin.plan(lambda state, replays: {**planned, "replays": replays})

        hello, plan = self.answer(plugin, request("plan", {"replays": [{"query": "q"}]}, id=2))

        self.assertEqual(hello["result"]["capabilities"], ["plan"])
        self.assertEqual(plan["result"], {**planned, "replays": [{"query": "q"}]})

    def test_a_folder_and_filters_reach_only_a_function_that_takes_them(self):
        scope = {"subtree": "health"}
        filters = [{"key": "tag", "op": "eq", "value": {"text": "ops"}}]
        seen = {}
        narrowing = Plugin("narrowing")
        narrowing.search(lambda state, query, limit, scope=None, filters=(): seen.update(
            scope=scope, filters=filters) or [])
        plain = Plugin("plain")
        plain.search(lambda state, query, limit: [])
        narrowed = request("search", {"query": "q", "limit": 1, "scope": scope,
                                      "filters": filters}, id=2)

        _, answered = self.answer(narrowing, narrowed)
        _, refused = self.answer(plain, narrowed)
        _, whole = self.answer(plain, request("search", {"query": "q", "limit": 1}, id=3))

        self.assertEqual(answered["result"], {"results": []})
        self.assertEqual(seen, {"scope": scope, "filters": filters})
        self.assertEqual(refused["error"]["data"], {"kind": "unsupported"})
        self.assertEqual(whole["result"], {"results": []})

    def test_a_list_gives_its_records_and_the_cursor_of_the_next_page(self):
        plugin, _ = notes()

        _, first, last = self.answer(
            plugin,
            request("list", {"cursor": None, "limit": 25}, id=2),
            request("list", {"cursor": "2", "limit": 25}, id=3),
        )

        self.assertEqual(first["result"], {"records": [{"id": "a", "body": "for alice"}], "next": "2"})
        self.assertIsNone(last["result"]["next"])

    def test_a_list_that_returns_two_records_as_a_tuple_gives_one_page(self):
        plugin = Plugin("reader")
        plugin.list(lambda state, cursor, limit: (Record(id="a", body="1"), Record(id="b", body="2")))

        _, listed = self.answer(plugin, request("list", {"cursor": None, "limit": 2}, id=2))

        self.assertEqual(listed["result"], {
            "records": [{"id": "a", "body": "1"}, {"id": "b", "body": "2"}], "next": None,
        })

    def test_a_slow_request_does_not_hold_back_a_quick_one(self):
        plugin = Plugin("reader")
        released = threading.Event()

        @plugin.get
        def get(state, id):
            if id == "slow" and not released.wait(5):
                raise Failure.timeout("the quick request did not run")
            released.set()
            return Record(id=id, body=id)

        _, slow, quick = self.answer(
            plugin, request("get", {"id": "slow"}, id=2), request("get", {"id": "quick"}, id=3)
        )

        self.assertEqual(slow["result"]["record"]["id"], "slow")
        self.assertEqual(quick["result"]["record"]["id"], "quick")

    def test_an_answer_that_is_not_json_is_malformed_and_the_next_one_still_goes(self):
        plugin = Plugin("reader")
        plugin.get(lambda state, id: Record(id=id, body=object()))

        _, broken, next_one = self.answer(
            plugin, request("get", {"id": "a"}, id=2), request("get", {"id": "b"}, id=3)
        )

        self.assertEqual(broken["error"]["data"], {"kind": "malformed"})
        self.assertEqual(next_one["error"]["data"], {"kind": "malformed"})

    def test_a_record_gives_each_field_that_it_has_and_a_naive_time_is_utc(self):
        plugin, _ = notes()

        _, got = self.answer(plugin, request("get", {"id": "n1"}, id=2))

        self.assertEqual(got["result"]["record"], {
            "id": "n1", "body": "text", "dir": "team", "name": "deploy.md",
            "preview": "Deploy it.",
            "created_at": "2026-10-14T09:00:00+00:00", "updated_at": "2026-10-15T00:00:00Z",
        })

    def test_a_record_with_a_blank_id_is_malformed(self):
        plugin = Plugin("reader")
        plugin.get(lambda state, id: Record(id=" ", body="text"))

        _, got = self.answer(plugin, request("get", {"id": "n1"}, id=2))

        self.assertEqual(got["error"]["data"], {"kind": "malformed"})

    def test_a_failure_has_its_kind_and_any_other_exception_is_other(self):
        plugin, _ = notes()

        _, missing, broken = self.answer(
            plugin, request("get", {"id": "missing"}, id=2), request("get", {"id": "broken"}, id=3)
        )

        self.assertEqual(missing["error"]["data"], {"kind": "not_found"})
        self.assertEqual(missing["error"]["message"], "no such note")
        self.assertEqual(broken["error"]["data"], {"kind": "other"})
        self.assertIn("RuntimeError: the store broke", broken["error"]["message"])

    def test_a_search_keeps_the_order_and_a_hit_with_no_score_has_none(self):
        plugin, _ = notes()

        _, found = self.answer(plugin, request("search", {"query": "deploy", "limit": 5}, id=2))

        self.assertEqual(found["result"]["results"], [
            {"record": {"id": "best", "body": "deploy"}, "score": 0.5},
            {"record": {"id": "next", "body": "deploy"}},
        ])

    def test_an_ingest_gets_the_turns_and_returns_the_token_when_the_function_returns_none(self):
        plugin, seen = notes()
        turns = [{"id": "t1", "role": "user", "text": "hi", "at": "2026-10-14T00:00:00Z"}]

        _, ingested = self.answer(
            plugin, request("ingest", {"token": "tok", "session": "s1", "turns": turns}, id=2)
        )

        self.assertEqual(ingested["result"], {"id": "tok"})
        self.assertEqual(seen["turns"], turns)

    def test_a_method_that_the_plugin_lacks_is_method_not_found(self):
        plugin = Plugin("reader")

        _, answer = self.answer(plugin, request("search", {"query": "x"}, id=2))

        self.assertEqual(answer["error"]["code"], -32601)

    def test_settings_that_initialize_refuses_fail_the_handshake(self):
        plugin, _ = notes()
        out = io.StringIO()

        plugin.serve([request("initialize", {"protocol_version": 1, "settings": {}})], out)

        self.assertEqual(json.loads(out.getvalue())["error"]["data"], {"kind": "validation"})

    def test_another_protocol_version_fails_the_handshake(self):
        plugin, _ = notes()
        out = io.StringIO()

        plugin.serve([request("initialize", {"protocol_version": 2})], out)

        self.assertIn("protocol 1, not 2", json.loads(out.getvalue())["error"]["message"])

    def test_a_notification_gets_no_answer_and_a_line_that_is_not_json_gets_a_parse_error(self):
        plugin, _ = notes()

        _, parse = self.answer(plugin, json.dumps({"jsonrpc": "2.0", "method": "note"}), "{not json")

        self.assertEqual(parse["error"]["code"], -32700)

    def test_run_answers_on_stdout_and_a_print_goes_to_stderr(self):
        plugin, _ = notes()
        stdin, stdout, stderr = io.StringIO(HELLO + "\n" + request("get", {"id": "n1"}, id=2) + "\n"), io.StringIO(), io.StringIO()
        saved = sys.stdin, sys.stdout, sys.stderr
        sys.stdin, sys.stdout, sys.stderr = stdin, stdout, stderr
        try:
            plugin.run()
        finally:
            sys.stdin, sys.stdout, sys.stderr = saved

        answers = [json.loads(line) for line in stdout.getvalue().splitlines()]
        self.assertEqual([answer["id"] for answer in answers], [1, 2])
        self.assertIn("a print does not reach stdout", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
