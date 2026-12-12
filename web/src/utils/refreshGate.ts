/**
 * Runs `fn` at most once per `intervalMs`. The first call runs immediately; calls inside
 * the window collapse into one trailing run at the end of it, so the last change of a
 * burst is never dropped.
 */
export function coalesce(fn: () => void, intervalMs: number) {
  let lastRun = Number.NEGATIVE_INFINITY;
  let timer: ReturnType<typeof setTimeout> | null = null;

  const run = () => {
    timer = null;
    lastRun = Date.now();
    fn();
  };

  const call = () => {
    if (timer !== null) return;
    const wait = lastRun + intervalMs - Date.now();
    if (wait <= 0) run();
    else timer = setTimeout(run, wait);
  };
  call.cancel = () => {
    if (timer !== null) clearTimeout(timer);
    timer = null;
  };
  return call;
}

/**
 * Skips a run while one with the same key is still in flight. A different key (the user
 * changed a filter) always starts, so the view never keeps showing the old selection.
 */
export function singleFlight(fn: () => Promise<void>, key: () => string) {
  let inFlight: string | null = null;
  return async () => {
    const k = key();
    if (inFlight === k) return;
    inFlight = k;
    try {
      await fn();
    } finally {
      if (inFlight === k) inFlight = null;
    }
  };
}
