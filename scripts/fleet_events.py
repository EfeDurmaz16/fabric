"""Extract managed Codex milestones from a private runner log on stdin."""

import argparse
import json
import re
import sys


ULID = re.compile(r"[0-7][0-9A-HJKMNP-TV-Z]{25}")
MAX_U64 = (1 << 64) - 1
MAX_EVENTS = 128
MAX_LINE = 512
KINDS = {
    b"AgentMessage": "agent_message",
    b"ToolStarted": "tool_started",
    b"ToolCompleted": "tool_completed",
}
PREFIX = (
    rb"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{6}Z  INFO "
    rb"fabricd::runner::activity: managed (first )?activity "
)


def events(source, job, attempt, generation, follow=False):
    """Only project an exact grant. Never print any input line or free text."""
    if (not ULID.fullmatch(job) or not ULID.fullmatch(attempt)
            or not re.fullmatch(r"[1-9][0-9]{0,19}", generation)
            or int(generation) > MAX_U64):
        raise ValueError("expected two canonical ULIDs and a positive generation")
    token = f"job={job} attempt={attempt} generation={generation}".encode("ascii")
    line = re.compile(
        PREFIX + token + rb" activity=(AgentMessage|ToolStarted|ToolCompleted)"
        rb" launch_elapsed_ms=(0|[1-9][0-9]{0,19})(?: sequence=([1-9][0-9]{0,2}))?\n"
    )
    previous = 0
    elapsed = 0
    skipping = False
    while chunk := source.readline(MAX_LINE + 1):
        if skipping or len(chunk) > MAX_LINE:
            skipping = not chunk.endswith(b"\n")
            continue
        match = line.fullmatch(chunk)
        if not match or not elapsed <= int(match[3]) <= MAX_U64:
            continue
        if match[1] and not match[4]:
            sequence = 1
        elif follow and not match[1] and match[4] and int(match[4]) >= 2:
            sequence = int(match[4])
        else:
            continue
        if not previous < sequence <= MAX_EVENTS:
            continue
        previous, elapsed = sequence, int(match[3])
        result = dict(job=job, attempt=attempt, generation=int(generation),
                      kind=KINDS[match[2]], launch_elapsed_ms=elapsed)
        if follow:
            result["sequence"] = sequence
        yield result
        if not follow or sequence == MAX_EVENTS:
            return


def milestone(source, job, attempt, generation):
    return next(events(source, job, attempt, generation), None)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--follow", action="store_true", help="flush up to 128 events for this grant")
    parser.add_argument("job")
    parser.add_argument("attempt")
    parser.add_argument("generation")
    args = parser.parse_args()
    status = 1
    try:
        for result in events(sys.stdin.buffer, args.job, args.attempt, args.generation, args.follow):
            print(json.dumps(result), flush=True)
            status = 0
    except ValueError as error:
        parser.error(str(error))
    return status


if __name__ == "__main__":
    sys.exit(main())
