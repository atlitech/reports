/**
 * Documents whose conversion a test starts, observes, and finishes on its own schedule.
 *
 * A held document loads a script from this listener, which answers only once the test releases it. The script blocks
 * the parser, so the conversion runs exactly as long as the test wants, and its request proves that the conversion
 * runs. That replaces sleeping and hoping. (An image would not do for the .NET server: see "Waiting for load" in
 * NOTES.md.) The server under test must allow it: UNRESTRICTED selects such networking. `pages` serves documents of
 * the test's own, for navigation and for storage, which need an origin.
 */

import { bindAddress, type Env, target } from "./server.ts";
import { Change } from "./tools.ts";

export const UNRESTRICTED: Env = { ReportsEngine__Network__Mode: "Unrestricted" };
const IMAGE = '<svg xmlns="http://www.w3.org/2000/svg" width="96" height="96"><rect width="96" height="96" fill="#00f"/></svg>';

type Page = { type: string; body: string; headers?: Record<string, string> };

export class Gate {
  /** Names, in the order their documents ran. */
  readonly started: string[] = [];
  /** Answered at once, by name. */
  readonly pages: Record<string, Page> = {};
  readonly url: string;
  readonly #released = new Set<string>();
  readonly #change = new Change();
  readonly #listener;
  #closed = false;

  constructor() {
    this.#listener = Bun.serve({
      port: 0,
      hostname: bindAddress(),
      idleTimeout: 0,
      fetch: async (request) => {
        const name = new URL(request.url).pathname.replace(/^\/+|\/+$/g, "");
        if (!this.#closed) this.started.push(name);
        this.#change.announce();
        const page = this.pages[name];
        if (page) return new Response(page.body, { headers: { "Content-Type": page.type, ...page.headers } });
        await this.#change.until(() => this.#closed || this.#released.has(name), 120);
        const [type, body] = name.startsWith("image") ? ["image/svg+xml", IMAGE] : ["text/javascript", ""];
        return new Response(body, { headers: { "Content-Type": type } });
      },
    });
    this.url = `http://${target.host}:${this.#listener.port}`;
  }

  document(name: string, body = "") {
    return `<!DOCTYPE html><title>${name}</title><script src="${this.url}/${name}"></script>${body}`;
  }

  /** Waits until all of these run. */
  async waitStarted(...names: string[]) {
    if (!(await this.#change.until(() => names.every((name) => this.started.includes(name)), 30)))
      throw new Error(`not all of ${names} did start; started: ${this.started}`);
  }

  release(...names: string[]) {
    for (const name of names) this.#released.add(name);
    this.#change.announce();
  }

  async close() {
    this.#closed = true;
    this.#change.announce();
    await this.#listener.stop(true);
  }
}
