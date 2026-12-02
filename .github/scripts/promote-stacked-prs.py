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
    Layer(95, "54b62d896e15bff795ff9e932b871aded2effe6f", 94),
    Layer(88, "ee8bec711dbfc4e5f496866835da99d7dd1b918e", 87),
    Layer(90, "f0c34e705d78b8b2c7dee5367bd64e48ef51b9a0", 88),
    Layer(91, "67b408457b09107b4982b07b81bfe51150c620b7", 90),
    Layer(92, "74d8639c190857d08aff477d91fdf7b04bcb3126", 90),
    Layer(83, "8fe68256995d9e4c8670b99dc021609039331ae9", 82),
    Layer(84, "0786d7fa3b4c8d1c72c4194043bb78db72fc8420", 83, (76,)),
    Layer(85, "c35164130cc146bfeffc2b34f65d38e3c4a25d8d", 84),
    Layer(116, "c7b20c12328e5a53a7fdcd6e0333a67ee70ca444", 85),
    Layer(86, "dac77fb66e5d12e9771b11849380005fd8207a30", 85),
    Layer(106, "96aa3942e5caa4f68fa5ef393bf7e5524759f11e", 86),
    Layer(117, "1be3f733c206cd2cd5345e71f63833df2688d401", 106),
)

# A successor can contain the reviewed parent without containing the parent's
# later GitHub-generated integration commit. That commit must be on main.
APPROVED_HEADS = {layer.number: layer.head for layer in LAYERS}
APPROVED_HEADS.update({
    76: "2992b36606bcc4e03aa4fa65f54996a6744889c6",
    82: "e0686d5f8146b5e0030e915a3f6443c3a1ad4133",
    87: "d053f1234384e1cfc65b55d3c609ba3f3ed11215",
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


def main() -> None:
    if os.environ.get("GITHUB_REPOSITORY") != REPO or os.environ.get("GITHUB_REF") != f"refs/heads/{BRANCH}":
        raise SystemExit("This controller runs only from Fabric main")
    if not os.environ.get("GH_TOKEN"):
        print("STACK_PROMOTION_TOKEN is unset. No pull requests changed.")
        return
    rule = graphql(
        """{ repository(owner:"EfeDurmaz16",name:"fabric") { ref(qualifiedName:"refs/heads/main") {
            branchProtectionRule { requiresStatusChecks requiredStatusCheckContexts }
        } } }"""
    )["repository"]["ref"]["branchProtectionRule"]
    if not rule or not rule["requiresStatusChecks"] or not REQUIRED <= set(rule["requiredStatusCheckContexts"]):
        raise SystemExit("Fabric main is missing required CI checks")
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
