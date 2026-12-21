# Stock Hermes baseline

Use the unmodified NousResearch/hermes-agent checkout at
`db230aed6d41b1bd3e48133980a7b491474c0bee` with Hermes installed into
`.venv314`. Each command imports a valid local Codex subscription into a
temporary Hermes home using Hermes auth helpers. Run only on an isolated
test machine. These are real model jobs. Use a fresh process per case.

```sh
# From the Hermes checkout, with the Fabric checkout in FABRIC
for name in normal saturation loss; do
  .venv314/bin/python "$FABRIC/examples/hermes/baseline/stock.py" "$name"
done
```

Select only gpt-6.2-sol rows in records.jsonl. Prior pilots include an
unsupported model (HTTP 400 in diagnostic) and a different model. The
earlier diagnostic and different-model pilots also encountered temporary
directory cleanup races. Exclude them from the comparison.

One gateway, one slot, stock dispatcher, persistent local dir per card.
Time starts immediately before dispatch, excluding gateway startup and
fixture creation. Events contain elapsed seconds, card ID, state, run ID
and whether the corrected expression was observed. The loss marker is
recorded after the managed worker exits. Tests are independently rerun
after observing terminal state. No token count or test completion timestamp
was captured. The retained local directory is not sandbox recovery.
