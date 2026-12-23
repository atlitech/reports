/** Time, waiting, and doing several things at once. Durations are in seconds, as in the servers' settings. */

export const sleep = (seconds: number) => Bun.sleep(seconds * 1000);

/** A clock that only goes forward. */
export const clock = () => performance.now() / 1000;

type Waiting = { timeout?: number; interval?: number };

/** Polls until `condition` gives something truthy, and returns it. `what` names it in the failure. */
export async function waitFor<T>(what: string, condition: () => T | Promise<T>, { timeout = 30, interval = 0.05 }: Waiting = {}) {
  const deadline = clock() + timeout;
  for (;;) {
    const value = await condition();
    if (value) return value as NonNullable<T>;
    if (clock() >= deadline) throw new Error(`waited ${timeout} s in vain for ${what}`);
    await sleep(interval);
  }
}

/** Calls `use` for each item, at most `limit` at a time; the results are in the items' order. */
export async function parallel<T, R>(limit: number, items: Iterable<T>, use: (item: T) => Promise<R>): Promise<R[]> {
  const results: Promise<R>[] = [];
  const running = new Set<Promise<unknown>>();
  for (const item of items) {
    if (running.size >= limit) await Promise.race(running);
    const result = use(item);
    results.push(result);
    const settled: Promise<unknown> = result.catch(() => {}).finally(() => running.delete(settled));
    running.add(settled);
  }
  return Promise.all(results);
}

/** Lets some wait until others have changed something. */
export class Change {
  #waiting = new Set<() => void>();

  announce() {
    for (const check of [...this.#waiting]) check();
  }

  /** Whether `reached` became true within `seconds`. */
  until(reached: () => boolean, seconds: number): Promise<boolean> {
    return new Promise((resolve) => {
      const finish = (result: boolean) => {
        clearTimeout(timer);
        this.#waiting.delete(check);
        resolve(result);
      };
      const check = () => reached() && finish(true);
      const timer = setTimeout(finish, seconds * 1000, false);
      this.#waiting.add(check);
      check();
    });
  }
}

/** The numbers from 0, or from `first`, up to but without `end`. */
export function range(first: number, end?: number, step = 1) {
  if (end === undefined) [first, end] = [0, first];
  return Array.from({ length: Math.ceil((end - first) / step) }, (_, n) => first + n * step);
}
