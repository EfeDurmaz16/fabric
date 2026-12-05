"""Promote pinned, reviewed Fabric PR layers using GitHub's protected auto-merge."""
from __future__ import annotations

import json
import os
import subprocess
import time
from dataclasses import dataclass

REPO = "EfeDurmaz16/fabric"
BRANCH = "main"
REQUIRED = {
    "hygiene", "check (macos-15)", "check (ubuntu-latest)",
    "sdk typescript (macos-15)", "sdk typescript (ubuntu-latest)",
    "bridge docker (ubuntu-latest)", "bridge interop (ubuntu-latest)",
    "deny (advisories)", "deny (bans licenses sources)", "docs check", "perf (macos-15)",
    "plan", "build-global-artifacts",
}
for arch in ("aarch64-apple-darwin", "x86_64-apple-darwin", "x86_64-unknown-linux-gnu"):
    REQUIRED.update((f"build-local-artifacts ({arch})", f"custom-release-smoke / smoke ({arch})"))


@dataclass(frozen=True)
class Layer:
    number: int
    head: str
    parent: int
    also_requires: tuple[int, ...] = ()


LAYERS = (
    Layer(89, "7bf1d9af55e4f4ea8f7629d68eb5be0c68dceddb", 66),
    Layer(95, "4b78fc7c0c79e961d4d23dd5b3586482d2a4d2d4", 94),
    Layer(88, "9dcc6858f08d135f5c817930f8a29e6f16faa722", 87),
    Layer(90, "c8163d353b128fed50738155a6bb41bf4d01af16", 88),
    Layer(91, "a4ae63831d08dcd3e9ded734841eb02ddae1407f", 90),
    Layer(92, "8d46fe6f9c11d406f2fd852bf48b70a72b81aad4", 90),
    Layer(83, "53ad14d36ace8788ab4c310b19813d8eb60159ab", 82),
    Layer(84, "bac3c584c1eae8f91f4adb0265a56051f823aab8", 83, (76,)),
    Layer(85, "2931824c11ac826649410bda993de5c61eb60bb3", 84),
    Layer(116, "a8a22cda469d8eacfe10be584a8acd55664192eb", 85),
    Layer(86, "1588fb7b04f5c2eb0a9ee6cbf21f658b53809ba5", 85),
    Layer(106, "fbfb642ecbc5a2b7fe5d234a93be5b354da2bc4d", 86),
    Layer(117, "68dab176ff6d7a2a0a8f8e3e8df92c80a6cac953", 106),
)

# These reviewed PRs require a manual merge after every applicable check completes.
# New PRs retain the normal protected auto-merge behavior.
MANUAL_MERGE_PRS = frozenset({83, 84, 85, 86, 88, 89, 90, 91, 92, 95, 106, 116, 117})

# A successor can contain the reviewed parent without containing the parent's
# later GitHub-generated integration commit. That commit must be on main.
APPROVED_HEADS = {layer.number: layer.head for layer in LAYERS}
APPROVED_HEADS.update({
    66: "3ba00fdcfabae3d9777c4437b48697b89d42f36f",
    76: "2992b36606bcc4e03aa4fa65f54996a6744889c6",
    82: "b112ac72957b295cee641f6e455835f569b11278",
    87: "db0d07c0986e55ceae3afa34f2f2a39e3892347e",
    94: "76bbdb9125663c71c3fe53796c1ec6c676c2f938",
})


def command(*args: str) -> str:
    return subprocess.check_output(args, text=True).strip()


def git(*args: str) -> str:
    return command("git", *args)


def api(path: str, *args: str):
    output = command("gh", "api", path, *args)
    return json.loads(output) if output else None


def graphql(query: str, **fields: str):
    args = [item for key, value in fields.items() for item in ("-f", f"{key}={value}")]
    return api("graphql", "-f", f"query={query}", *args)["data"]


def pull(number: int, *args: str):
    return api(f"repos/{REPO}/pulls/{number}", *args)


def ancestor(commit: str, tip: str) -> bool:
    result = subprocess.run(("git", "merge-base", "--is-ancestor", commit, tip), check=False)
    if result.returncode > 1:
        result.check_returncode()
    return result.returncode == 0


def clean_merge(left: str, right: str) -> str | None:
    result = subprocess.run(("git", "merge-tree", "--write-tree", left, right),
                            check=False, capture_output=True, text=True)
    if result.returncode == 1:
        return None
    result.check_returncode()
    return result.stdout.splitlines()[0]


def authorized_update(approved: str, candidate: str, tip: str) -> bool:
    parents = git("show", "-s", "--format=%P", candidate).split()
    return (
        len(parents) == 2 and parents[0] == approved and ancestor(parents[1], tip)
        and git("rev-parse", f"{candidate}^{{tree}}") == clean_merge(approved, parents[1])
    )


def refresh(number: int) -> str:
    git("fetch", "--quiet", "--no-tags", "origin", f"+refs/heads/{BRANCH}:refs/remotes/origin/{BRANCH}",
        f"+refs/pull/{number}/head:refs/stack-promotion/{number}")
    return git("rev-parse", f"origin/{BRANCH}")


def review(pr: dict) -> tuple[bool, bool]:
    data = graphql(
        """query($id:ID!) { node(id:$id) { ... on PullRequest {
            autoMergeRequest { enabledAt }
            reviewDecision
            reviewThreads(first:100) { totalCount nodes { isResolved } }
        } } }""",
        id=pr["node_id"],
    )["node"]
    threads = data["reviewThreads"]
    cleared = (data["reviewDecision"] in (None, "APPROVED")
               and threads["totalCount"] == len(threads["nodes"])
               and all(thread["isResolved"] for thread in threads["nodes"]))
    return cleared, data["autoMergeRequest"] is not None


def promote(layer: Layer) -> None:
    pr = pull(layer.number)
    if pr["state"] != "open":
        return
    parent = pull(layer.parent)
    deps = [parent, *(pull(number) for number in layer.also_requires)]
    if any(not dep["merged"] or dep["base"]["ref"] != BRANCH for dep in deps):
        print(f"#{layer.number} awaits its main merges")
        return
    if (pr["head"]["repo"]["full_name"] != REPO
            or pr["base"]["ref"] not in (parent["head"]["ref"], BRANCH)):
        print(f"#{layer.number} no longer matches its declared lineage")
        return
    cleared, armed = review(pr)
    if not cleared or armed:
        return

    tip = refresh(layer.number)
    if not all(ancestor(dep["merge_commit_sha"], tip) and ancestor(dep["head"]["sha"], tip)
               for dep in deps):
        print(f"#{layer.number} awaits preserved parent ancestry")
        return
    head = pr["head"]["sha"]
    if head != git("rev-parse", f"refs/stack-promotion/{layer.number}"):
        raise RuntimeError("PR head changed during fetch")
    if head != layer.head and not authorized_update(layer.head, head, tip):
        print(f"#{layer.number} has an unapproved head")
        return
    if not all(ancestor(APPROVED_HEADS[dep["number"]], head) for dep in deps):
        print(f"#{layer.number} does not contain its approved dependencies")
        return
    if clean_merge(tip, head) is None:
        print(f"#{layer.number} conflicts with main")
        return

    if pr["base"]["ref"] != BRANCH:
        pr = pull(layer.number, "--method", "PATCH", "-f", f"base={BRANCH}")
    if pr["head"]["sha"] != head or pr["base"]["ref"] != BRANCH:
        raise RuntimeError("PR moved while retargeting")

    if head == layer.head:
        if ancestor(tip, head):
            print(f"#{layer.number} needs a fresh reviewed CI head")
            return
        api(f"repos/{REPO}/pulls/{layer.number}/update-branch", "--method", "PUT", "-f", f"expected_head_sha={head}")
        for _ in range(25):
            time.sleep(2)
            pr = pull(layer.number)
            if pr["head"]["sha"] != head:
                break
        else:
            raise RuntimeError("GitHub has not published the updated head yet")
        tip = refresh(layer.number)
        head = pr["head"]["sha"]
        if head != git("rev-parse", f"refs/stack-promotion/{layer.number}") or not authorized_update(layer.head, head, tip):
            raise RuntimeError("GitHub did not return the expected clean integration commit")
    pr = pull(layer.number)
    if (pr["state"] != "open" or pr["base"]["ref"] != BRANCH or pr["head"]["sha"] != head
            or clean_merge(tip, head) is None):
        return
    cleared, armed = review(pr)
    if not cleared or armed:
        return
    if pr["draft"]:
        graphql(
            """mutation($id:ID!) { markPullRequestReadyForReview(input:{pullRequestId:$id}) {
                pullRequest { id }
            } }""",
            id=pr["node_id"],
        )
    if layer.number in MANUAL_MERGE_PRS:
        print(f"#{layer.number} ready for manual verification on {head}")
        return
    result = graphql(
        """mutation($id:ID!, $sha:GitObjectID!) {
            enablePullRequestAutoMerge(input:{pullRequestId:$id,expectedHeadOid:$sha,mergeMethod:MERGE}) {
                pullRequest { number autoMergeRequest { enabledAt } }
            }
        }""",
        id=pr["node_id"], sha=head,
    )["enablePullRequestAutoMerge"]["pullRequest"]
    if result["autoMergeRequest"] is None:
        raise RuntimeError("GitHub did not arm auto-merge")
    print(f"#{layer.number} armed for protected auto-merge")


def require_protected_main() -> None:
    # The branch summary exposes required contexts without Administration permission.
    branch = api(f"repos/{REPO}/branches/{BRANCH}")
    protection = branch.get("protection") or {}
    required = protection.get("required_status_checks") or {}
    contexts = required.get("contexts") or []
    if (branch.get("protected") is not True or protection.get("enabled") is not True
            or required.get("enforcement_level") not in ("non_admins", "everyone")
            or not REQUIRED <= set(contexts)):
        raise SystemExit("Fabric main is missing required CI checks")


def main() -> None:
    if os.environ.get("GITHUB_REPOSITORY") != REPO or os.environ.get("GITHUB_REF") != f"refs/heads/{BRANCH}":
        raise SystemExit("This controller runs only from Fabric main")
    if not os.environ.get("GH_TOKEN"):
        print("STACK_PROMOTION_TOKEN is unset. No pull requests changed.")
        return
    require_protected_main()
    failed = []
    for layer in LAYERS:
        try:
            promote(layer)
        except (RuntimeError, subprocess.CalledProcessError) as error:
            print(f"#{layer.number} stopped: {error}", flush=True)
            failed.append(layer.number)
    if failed:
        raise SystemExit(f"Review workflow diagnostics for {failed}")


if __name__ == "__main__":
    main()
