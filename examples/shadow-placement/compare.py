"""Compare one operator assignment with a captured Fabric placement preview."""

import argparse
import json
import sys


def compare(plan, job, assigned):
    if plan["job"] != job:
        raise ValueError("preview belongs to a different job")
    candidates = {row["node"]: row for row in plan["candidates"]}
    selected = plan["recommended"]
    decided_at = plan["decided_at_ms"]

    def evidence(node):
        if node is None:
            return None
        row = candidates.get(node)
        if row is None:
            return {"node": node, "verdict": None, "observation_age_ms": None}
        measurement = row["measurement"]
        measured_at = measurement["measured_at_ms"] if measurement else None
        age = None
        if measured_at is not None and measured_at <= decided_at:
            age = decided_at - measured_at
        return {"node": node, "verdict": row["verdict"], "observation_age_ms": age}

    if selected is None:
        outcome = "no_recommendation"
    elif selected == assigned:
        outcome = "match"
    else:
        outcome = "different"
    return {
        "job": job,
        "revision": plan["revision"],
        "decided_at_ms": decided_at,
        "comparison": outcome,
        "operator_assignment": evidence(assigned),
        "would_select": evidence(selected),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("job", help="job ID from the operator assignment")
    parser.add_argument("assigned", help="node ID assigned by the operator")
    args = parser.parse_args()
    try:
        plan = json.load(sys.stdin)["placement_plan"]
        report = compare(plan, args.job, args.assigned)
    except (KeyError, TypeError, ValueError) as error:
        parser.exit(1, f"invalid placement preview: {error}\n")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
