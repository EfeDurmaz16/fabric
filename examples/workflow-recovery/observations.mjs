// Workflow may retry a step after it has already appended a frame. The sequence
// is assigned in the workflow body, so replay cannot advance it a second time.
export async function readObservation(stream, sequence) {
  const reader = stream.getReader();
  try {
    for (;;) {
      const next = await reader.read();
      if (next.done) throw new Error(`Workflow ended before observation ${sequence}`);
      const observed = next.value?.sequence;
      if (!Number.isSafeInteger(observed) || observed < 0) {
        throw new Error("Workflow observation has an invalid sequence");
      }
      if (observed > sequence) {
        throw new Error(`Workflow skipped observation ${sequence}`);
      }
      if (observed === sequence) return next.value;
    }
  } finally {
    await reader.cancel();
  }
}
