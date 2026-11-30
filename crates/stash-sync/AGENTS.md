# stash-sync

Read the root `AGENTS.md` first.

## Layout

Each mount has one `Queue`, over its folder `mounts/<name>/`. A stream is one
ordered source of write-back records: today an agent session (from hooks) or an
ingest stream. Each stream has one log, `streams/<s>/log/<seq>.json`, and each
consumer keeps one cursor in it (`ConsumerId`, `layout_is_stable`): each writer
in `streams/<s>/cursors/writer_<writer>.json`, and the read tracker in
`streams/<s>/cursors/reader_signals.json`. A writer is a source of the mount
that writes back.

- **One task writes the queue of a mount: its queue actor** (`QueueHandle`
  starts it). It records each hook, appends each ingest, reads the transcripts,
  keeps the count of each session in `notes.json` only for a mount with
  extraction (`Queue::with_extraction`,
  `a_capture_for_a_mount_without_extraction_asks_for_nothing_and_counts_nothing`),
  applies the due rule for a hook that asks for notes (`QueueHandle::handle_hook`,
  `QueueHandle::handle_tool_end`), adds the text of each ingest batch
  (`QueueHandle::handle_ingest`,
  `a_note_count_adds_its_characters_and_the_count_past_the_limit_gets_the_request`),
  starts the count again when the daemon saves a note of the session
  (`QueueHandle::note_saved`,
  `the_text_before_a_saved_note_does_not_count_at_the_next_read`), and trims.
  It does these one after another, so no two meet in a log and no lock is
  needed. Its write methods on `Queue` are `pub(crate)`, so no other crate can
  write a log. The registry starts the queue actor at the first turn or
  `create`, also for a folder that waits for its `create`, and `delete` stops
  it before it removes the folder. A writer only reads the logs, and writes its own cursors and its
  own `terminal/`.
- **A record is an enum, one variant for each kind** (`Record`). Each variant
  holds only its own fields, for example `read_to` only on `Record::Turns`.
- **Producers append, writers send, and neither waits for the other.** A
  turn-end hook writes `transcript.json` (the harness, and where the transcript
  is) only when it changes (`only_a_hook_that_changes_the_source_writes_it`).
  Before the queue actor answers the hook, it reads the transcript and durably
  appends one `Record::Turns`
  (`a_hook_is_not_acknowledged_before_its_transcript_is_durably_captured`,
  `the_queue_actor_reads_a_hook_at_once_and_its_append_wakes_the_writer`). With
  extraction, it writes the count first
  (`the_count_is_written_before_the_turns_are_appended`), also for a mount with
  no writer, whose read tracker gets the turns
  (`a_mount_with_notes_and_no_writer_counts_and_its_read_tracker_gets_the_turns`).
  A transcript that disappears before the append fails the hook, so Stash never
  acknowledges content that exists only outside it. An ingest batch is checked
  and appended as one `Record::Ingest` before the answer
  (`an_ingest_is_on_disk_when_the_queue_actor_answers_and_a_stopped_one_refuses`).
- **A read starts at the byte where the last one stopped**, and takes only
  complete lines (`a_line_still_being_written_waits_for_the_next_read`). Only
  the queue actor writes `transcript.json`. Each `Record::Turns` carries the
  byte that its read reached (`read_to`), so a crash before `transcript.json`
  is saved reads nothing twice
  (`a_crash_between_the_append_and_the_offset_reads_nothing_twice`). A
  transcript shorter than the offset was rewritten: the read goes on after the
  last entry read, or from the end when that entry is gone
  (`a_rewritten_transcript_resumes_after_the_last_entry_read`,
  `a_rewritten_transcript_without_the_last_entry_read_goes_on_from_its_end`).
  Claude Code and Codex compact by appending, which is not a rewrite. The queue
  actor also reads each transcript that is not closed at start and every
  `SyncOptions::scan_interval`, so a missed hook costs nothing
  (`the_next_engine_reads_what_the_last_one_left_unread`).
- **Each writer reads from its own cursor**, and takes one group from each
  stream in turn, so a large stream does not delay the others
  (`a_stream_with_many_records_gets_one_group_per_pass_like_any_other`,
  `each_writer_sends_every_record_from_its_own_cursor`). A writer whose source
  did not start keeps its cursor for the next start
  (`a_writer_whose_source_did_not_start_keeps_its_records_for_the_next_start`).
- **Each writer groups as its source says** (`Ingests::grouping`, `Grouping`
  in `stash-backend`), because the call limits belong to the store. By default,
  turn records wait until 3 are queued or the newest is 30 s old; then all go,
  cut into calls of at most 50 turns and 50 KB
  (`a_writer_groups_as_its_kind_says_and_a_kind_that_says_nothing_gets_the_default`,
  `three_turn_records_of_a_stream_go_out_as_one_event`,
  `fewer_turn_records_wait_until_the_newest_is_thirty_seconds_old`,
  `a_group_is_cut_into_calls_before_each_passes_fifty_kilobytes`). An ingest
  record is one call, at once (`an_ingest_record_goes_out_alone_and_at_once`).
- **The range of a group is saved before its first send** (`Cursor::sending`),
  so a send again after a failure or a crash covers the same records with the
  same keys (`a_group_sent_again_after_a_failure_covers_the_same_records`).
- **A failure holds only its own stream.** An error that is not about the group
  makes that stream wait (`BackoffPolicy`); the others go on
  (`a_failing_group_holds_only_its_own_stream_and_keeps_its_range`). A group
  that the store refuses, or that fails `BackoffPolicy::max_attempts` times in a
  row, goes to `writers/<w>/terminal/`
  (`a_refused_group_goes_to_terminal_at_once_and_the_stream_goes_on`,
  `a_group_that_fails_its_last_attempt_goes_to_terminal_and_the_stream_goes_on`).
  `redrive` moves it to `writers/<w>/redrive/`, and only that writer sends it
  again, once, even while its stream waits; a failure puts it back in
  `terminal/` (`a_redriven_group_is_sent_again_and_leaves_terminal`,
  `a_redriven_group_gets_one_send_and_goes_back_to_terminal_when_it_fails`,
  `a_redriven_group_is_sent_even_while_its_stream_waits`).
- **An update** (`dequeue_failed`) puts the failed groups of a kind that stops
  or moves in `writers/<w>/dequeued/`, which nothing reads. It changes no cursor
  of a writer that stays, so the queued records of a kind that moves go to the
  new destination. An added writer starts at the end of each log
  (`start_writer_at`, `a_writer_started_at_the_end_of_each_log_sends_nothing_from_before_it`,
  `nothing_sends_a_dequeued_group_also_after_a_redrive_and_after_a_writer_of_the_same_name_comes_back`).
- **A stop never ends a step on disk.** A writer stops only while it waits on a
  send or a sleep; each disk step runs to its end on a blocking thread
  (`a_writer_that_does_not_answer_does_not_delay_another_writer_and_a_stop_ends_its_send`).
- **A writer never polls.** It wakes on an append (`QueueHandle::appends`), at
  the end of a wait, and every `SyncOptions::scan_interval`; the scan also
  finds a group that `redrive` moved from the CLI
  (`a_held_group_goes_out_at_the_first_scan_after_its_hold_ends_with_no_other_wake`,
  `a_failing_stream_is_sent_again_when_its_wait_ends_with_no_other_wake`).
- **A record goes when every consumer has passed it** (`Queue::trim_sent_records`,
  `a_trim_deletes_only_what_every_writer_has_sent`,
  `the_trim_keeps_each_record_until_the_read_tracker_takes_it`). The newest
  record of a log stays, because its seq gives the next one. A stream that every
  consumer has passed goes after `SyncOptions::idle_stream`
  (`a_stream_that_every_writer_has_sent_goes_once_it_is_idle`). A hook session
  goes only once its transcript is gone, because its `transcript.json` goes
  with it and a resumed session would be read again from byte 0
  (`a_hook_session_stays_while_its_transcript_exists_and_goes_once_it_is_gone`).
  A stream with no transcript also waits until its count is idle
  (`a_stream_with_no_record_and_no_transcript_goes_once_its_count_is_idle`).
  The trim first renames the folder into `removing/`, so a writer never sees
  the records of a stream without its cursors.
- **A workspace sends a mount only the turns from its attach onward.** The read
  drops each transcript entry from before the `since` of `transcript.json`
  (`a_turn_written_before_the_attach_is_not_appended`). The registry sets
  `since` from the route that holds the `cwd` of the session; a payload with no
  `cwd` gives no `since`, which sends more turns, never fewer
  ([why](../../docs/design/decisions.md#a-workspace-sends-a-mount-only-the-turns-from-its-attach-onward)).
  A detach closes each stream of the workspace after one last read
  (`QueueHandle::close`). A closed stream is read again only after its next
  hook to the mount (`a_closed_stream_is_not_read_until_its_next_hook`). Each
  hook records the `cwd` in `transcript.json` for the close to compare.
- **No write makes the mount folder.** Only `create` makes `mounts/<name>/`.
  `Queue::write` makes only the folders beneath it, so a write after `delete`
  fails with `NotFound`
  (`a_write_makes_the_folders_beneath_the_mount_folder_but_never_the_mount_folder`).

## Open work

1. **A tool result whose call was in an earlier read has no tool name**,
   because a read names a tool only from the calls that it read. Each hook reads
   a whole turn, so only a read in the middle of a turn, at start, can split a
   call from its result.
2. **Per-sink selection.** Each writer gets each record. When a writer must
   choose, add one default method on `AnySource`, and call it in `next_group`.
