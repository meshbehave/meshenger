import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { coalesce, singleFlight } from "./refreshGate";

describe("coalesce", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(1_000_000);
  });
  afterEach(() => vi.useRealTimers());

  it("runs the first call at once and collapses a burst into one trailing run", () => {
    const fn = vi.fn();
    const call = coalesce(fn, 10_000);
    for (let i = 0; i < 20; i++) call();
    expect(fn).toHaveBeenCalledTimes(1);

    vi.advanceTimersByTime(9_999);
    expect(fn).toHaveBeenCalledTimes(1);
    vi.advanceTimersByTime(1);
    expect(fn).toHaveBeenCalledTimes(2);

    vi.advanceTimersByTime(60_000);
    expect(fn).toHaveBeenCalledTimes(2);
  });

  it("runs immediately again after a quiet interval", () => {
    const fn = vi.fn();
    const call = coalesce(fn, 10_000);
    call();
    vi.advanceTimersByTime(10_000);
    call();
    expect(fn).toHaveBeenCalledTimes(2);
  });

  it("cancel drops a pending trailing run", () => {
    const fn = vi.fn();
    const call = coalesce(fn, 10_000);
    call();
    call();
    call.cancel();
    vi.advanceTimersByTime(20_000);
    expect(fn).toHaveBeenCalledTimes(1);
  });
});

describe("singleFlight", () => {
  it("skips while a run with the same key is in flight", async () => {
    let release: () => void = () => {};
    const fn = vi.fn(
      () =>
        new Promise<void>((resolve) => {
          release = resolve;
        }),
    );
    const run = singleFlight(fn, () => "a");

    const first = run();
    await run();
    expect(fn).toHaveBeenCalledTimes(1);

    release();
    await first;
    const second = run();
    expect(fn).toHaveBeenCalledTimes(2);
    release();
    await second;
  });

  it("starts a run when the key changed", async () => {
    let key = "a";
    const fn = vi.fn(() => new Promise<void>(() => {}));
    const run = singleFlight(fn, () => key);
    void run();
    key = "b";
    void run();
    expect(fn).toHaveBeenCalledTimes(2);
  });

  it("clears the flag when the run throws", async () => {
    const fn = vi.fn().mockRejectedValueOnce(new Error("boom"));
    const run = singleFlight(fn, () => "a");
    await expect(run()).rejects.toThrow("boom");
    await run();
    expect(fn).toHaveBeenCalledTimes(2);
  });
});
