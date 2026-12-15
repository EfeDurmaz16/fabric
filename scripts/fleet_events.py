"""Extract one managed Codex milestone from a private runner log on stdin."""

import argparse
import json
import re
import sys


ULID = re.compile(r"[0-7][0-9A-HJKMNP-TV-Z]{25}")
MAX_U64 = (1 << 64) - 1
MAX_LINE = 512
KINDS = {
    b"AgentMessage": "agent_message",
    b"ToolStarted": "tool_started",
    b"ToolCompleted": "tool_completed",
}
PREFIX = (
    rb"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{6}Z  INFO "
    rb"fabricd::runner::activity: managed first activity "
)


def milestone(source, job, attempt, generation):
    """Only project an exact grant. Never print any input line or free text."""
    if (not ULID.fullmatch(job) or not ULID.fullmatch(attempt)
            or not re.fullmatch(r"[1-9][0-9]{0,19}", generation)
            or int(generation) > MAX_U64):
        raise ValueError("expected two canonical ULIDs and a positive generation")
    token = f"job={job} attempt={attempt} generation={generation}".encode("ascii")
    line = re.compile(
        PREFIX + token + rb" activity=(AgentMessage|ToolStarted|ToolCompleted)"
        rb" launch_elapsed_ms=(0|[1-9][0-9]{0,19})\n"
    )
    skipping = False
    while chunk := source.readline(MAX_LINE + 1):
        if skipping or len(chunk) > MAX_LINE:
            skipping = not chunk.endswith(b"\n")
            continue
        match = line.fullmatch(chunk)
        if match and int(match[2]) <= MAX_U64:
            return dict(job=job, attempt=attempt, generation=int(generation),
                        kind=KINDS[match[1]], launch_elapsed_ms=int(match[2]))
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("job")
    parser.add_argument("attempt")
    parser.add_argument("generation")
    args = parser.parse_args()
    try:
        result = milestone(sys.stdin.buffer, args.job, args.attempt, args.generation)
    except ValueError as error:
        parser.error(str(error))
    if result is None:
        return 1
    print(json.dumps(result), flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
