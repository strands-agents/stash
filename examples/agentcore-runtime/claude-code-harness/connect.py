#!/usr/bin/env python3
"""Open a command shell for the standalone Claude and Stash Runtime."""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import re
import shlex
import sys
import termios
import tty
import uuid
from pathlib import Path

from bedrock_agentcore.runtime import AgentCoreRuntimeClient
from bedrock_agentcore.runtime.shell import ShellChannel

HERE = Path(__file__).resolve().parent
SESSION_ID = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._:-]{32,127}$")


def session_id(value: str) -> str:
    if not SESSION_ID.fullmatch(value):
        raise argparse.ArgumentTypeError(
            "session ID must be 33-128 safe Runtime session characters"
        )
    return value


def load_runtime() -> tuple[str, str]:
    try:
        config = json.loads((HERE / "runtime_config.json").read_text(encoding="utf-8"))
        arn = config["runtime_arn"]
    except (FileNotFoundError, KeyError, json.JSONDecodeError) as error:
        raise SystemExit("runtime_config.json is missing or invalid; run deploy.py first") from error
    parts = arn.split(":")
    if len(parts) < 6 or not parts[3]:
        raise SystemExit("runtime_config.json contains an invalid Runtime ARN")
    return arn, parts[3]


async def stream(shell, command: str) -> None:
    await shell.send(command)
    async for frame in shell:
        if frame.channel == ShellChannel.STDOUT:
            os.write(sys.stdout.fileno(), frame.payload)
        elif frame.channel == ShellChannel.STDERR:
            os.write(sys.stderr.fileno(), frame.payload)
        elif frame.channel in (ShellChannel.STATUS, ShellChannel.CLOSE):
            return


async def interactive(shell, command: str) -> None:
    settings = termios.tcgetattr(sys.stdin)
    try:
        tty.setraw(sys.stdin.fileno())
        columns, rows = os.get_terminal_size()
        await shell.resize(columns, rows)
        await shell.send(command)
        loop = asyncio.get_running_loop()
        queue: asyncio.Queue[bytes | None] = asyncio.Queue()

        def read_stdin() -> None:
            data = os.read(sys.stdin.fileno(), 4096)
            queue.put_nowait(data or None)

        async def send_stdin() -> None:
            while (data := await queue.get()) is not None:
                await shell.send_bytes(data)

        loop.add_reader(sys.stdin.fileno(), read_stdin)
        sender = asyncio.create_task(send_stdin())
        try:
            async for frame in shell:
                if frame.channel == ShellChannel.STDOUT:
                    os.write(sys.stdout.fileno(), frame.payload)
                elif frame.channel == ShellChannel.STDERR:
                    os.write(sys.stderr.fileno(), frame.payload)
                elif frame.channel in (ShellChannel.STATUS, ShellChannel.CLOSE):
                    return
        finally:
            loop.remove_reader(sys.stdin.fileno())
            sender.cancel()
            try:
                await sender
            except asyncio.CancelledError:
                pass
    finally:
        termios.tcsetattr(sys.stdin, termios.TCSADRAIN, settings)
        print()


async def run(args: argparse.Namespace) -> None:
    runtime_arn, region = load_runtime()
    session_id = args.session or str(uuid.uuid4())
    client = AgentCoreRuntimeClient(region=region)
    prefix = (
        f"STASH_RUNTIME_SESSION_ID={shlex.quote(session_id)} "
        "/opt/stash-runtime/run-with-stash.sh"
    )
    if args.prompt:
        command = f"{prefix} --prompt {shlex.quote(args.prompt)}; exit\n"
    elif args.cmd:
        command = f"{prefix} --command {shlex.quote(args.cmd)}; exit\n"
    else:
        command = f"{prefix}\n"

    print(f"Runtime: {runtime_arn}", file=sys.stderr)
    print(f"Session: {session_id}", file=sys.stderr)
    async with client.open_shell(
        runtime_arn=runtime_arn,
        session_id=session_id,
        shell_id=str(uuid.uuid4()),
    ) as shell:
        if args.prompt or args.cmd:
            await stream(shell, command)
        else:
            await interactive(shell, command)
    print(f"Reconnect with: python connect.py --session {session_id}", file=sys.stderr)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--session",
        type=session_id,
        help="reuse a 33-128 character Runtime session ID",
    )
    parser.add_argument("--prompt", help="run one Claude prompt")
    parser.add_argument("--cmd", help="run one shell command")
    arguments = parser.parse_args()
    if arguments.prompt and arguments.cmd:
        parser.error("--prompt and --cmd cannot be used together")
    try:
        asyncio.run(run(arguments))
    except KeyboardInterrupt:
        print("\nDisconnected", file=sys.stderr)


if __name__ == "__main__":
    main()
