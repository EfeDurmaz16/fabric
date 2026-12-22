"""Export allowlisted metrics from the three private runs."""
import json
from pathlib import Path


def report(policy):
    folder = Path("runs") / policy
    rows = [json.loads(line) for line in (folder / "provider.log").read_text().splitlines()]

    def event(key, name=None):
        return next(r for r in rows if r.get(key) and (not name or r.get("name") == name))

    receipt = json.loads((folder / "treatment.json").read_text())
    sessions = [row["sessionHash"] for row in rows if "sessionHash" in row]
    if not (receipt["valid_patch"] and len(sessions) == 2 and sessions[0] == sessions[1]
            and event("historyVerified")["phase"] == "b"):
        raise ValueError("Missing history or patch verification")
    result = dict(policy=policy, total_ms=receipt["ms"], delay=event("reserveDelay")["reserveDelay"],
                  edit=event("checkpoint")["edit"], restore_ms=event("restoreMs")["restoreMs"],
                  verified_ms=event("syntaxVerified")["verifiedMs"],
                  source_ready_ms=event("imageReady")["ms"],
                  checkpoint_ms=event("checkpoint")["ms"],
                  target_ready_ms=event("targetRuntimeReady")["ms"])
    usd = 0
    for name in ("e2b", "daytona"):
        opened = event("opened", name)
        deleted = event("deleted", name)
        if not deleted["verified404"]:
            raise ValueError("Cleanup missing")
        stop = event("destroyRequested", name)["ms"]
        seconds = (stop - opened["ms"]) / 1000
        usd += seconds * (opened["cpuCount"] * 0.000014 + opened["memoryMB"] / 1024 * 0.0000045)
        result[name] = dict(seconds=seconds, cpu=opened["cpuCount"], memory_mb=opened["memoryMB"],
                            opening_ms=event("opening", name)["ms"], opened_ms=opened["ms"],
                            stop_ms=stop, absent_ms=deleted["ms"])
    result["compute_usd"] = round(usd, 8)
    return result


results = [report(p) for p in ("auto-cost", "auto-performance", "auto-balance")]
if len({r["edit"] for r in results}) != 1:
    raise ValueError("Different initial edits")
print(json.dumps(results, indent=2))
