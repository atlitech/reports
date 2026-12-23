/** Servers that come and go behind a load balancer: no request is lost, and new servers get work. */

import { above, equal, ok } from "./assert.ts";
import { assertConverted, Case, only } from "./case.ts";
import { UNRESTRICTED } from "./gate.ts";
import type { Connection, Response } from "./http.ts";
import { Pdf } from "./pdf.ts";
import { encode, type Env, jsonHeaders, Server } from "./server.ts";
import { clock, range, sleep, waitFor } from "./tools.ts";

const BODY = encode({ html: "<!DOCTYPE html><title>drained</title><p>x" });

/** Converts over one kept connection after another, as a proxy in front of the server would. */
class Client {
  /** What went wrong. */
  readonly lost: string[] = [];
  readonly answered: { asked: number; closes: boolean }[] = [];
  readonly #finished: Promise<void>;
  #quit = false;

  constructor(readonly server: Server) {
    this.#finished = this.#run();
  }

  /** Waits for the last answer. */
  stop() {
    this.#quit = true;
    return this.#finished;
  }

  async #run() {
    while (!this.#quit) {
      const connection = this.server.connect();
      try {
        await this.#use(connection);
      } catch (error) {
        this.lost.push(`${clock()}: ${error}`);
        await sleep(0.1);
      } finally {
        connection.close();
      }
    }
  }

  async #use(connection: Connection) {
    for (let closes = false; !closes && !this.#quit; ) {
      const asked = clock();
      connection.sendRequest("POST", "/convert", jsonHeaders(), BODY);
      const response = await connection.readResponse();
      closes = response.header("connection")?.toLowerCase() === "close";
      this.answered.push({ asked, closes });
      if (response.status !== 200 || !response.complete) this.lost.push(`${asked}: ${response}`);
    }
  }
}

/** Whether the server refuses new connections, or answers them with anything but 200. */
async function refuses(server: Server) {
  return server.get("/health/live").then(({ status }) => status !== 200, () => true);
}

/** HostOptions:DrainDelay. Other machines go on sending until they have heard that the server leaves. */
@only("rust", "The .NET server has no HostOptions:DrainDelay; both stop at once without it: ShutdownTests.")
export class DrainTests extends Case {
  override cost = 16;
  readonly DELAY = 6;
  override env = null;

  startDraining(more: Env = {}) {
    return this.serve({
      HostOptions__DrainDelay: `00:00:0${this.DELAY}`, ReportsServer__Limits__MaxConcurrentRequestsPerCaller: 64, ...more,
    });
  }

  assertCloses(response: Response, status: number) {
    equal([response.status, response.header("connection")], [status, "close"], response);
  }

  async test_nothing_is_lost() {
    const server = await this.startDraining();
    const clients = range(16).map(() => new Client(server));
    for (const client of clients) this.cleanup(() => client.stop());
    await waitFor("an answer for each client", () => clients.every(({ answered }) => answered.length));
    const idle = this.closing(server.connect());
    idle.sendRequest("GET", "/health/live");
    equal((await idle.readResponse()).header("connection"), null);
    await server.terminate();
    const sent = clock();
    // The signal takes a moment through the container's init process.
    await waitFor("an unready server", async () => (await server.get("/health/ready")).status === 503, { timeout: this.DELAY / 2 });
    const noticed = clock();
    this.assertCloses(await server.get("/health/ready"), 503);
    equal((await server.get("/health/ready")).json(), { status: "Unhealthy" });
    this.assertCloses(await server.get("/health/live"), 200);
    const response = await server.convert("<title>new</title>");
    this.assertCloses(response, 200);
    equal(new Pdf(response.body).title, "new");
    // A connection that was idle all along gets one more response, too.
    idle.sendRequest("POST", "/convert", jsonHeaders(), BODY);
    this.assertCloses(await idle.readResponse(), 200);
    ok(await idle.closedByServer());
    // The load balancer has noticed well before the delay ends.
    await sleep(Math.max(0, sent + this.DELAY - 1.5 - clock()));
    equal(await server.exitCode(), null);
    await Promise.all(clients.map((client) => client.stop()));
    for (const { lost, answered } of clients) {
      equal(lost, []);
      const late = answered.filter(({ asked }) => asked > noticed);
      ok(late.length, "a client got no answer during the drain");
      ok(late.every(({ closes }) => closes), "a response during the drain kept its connection");
    }
    equal(await server.waitForExit(30), 0);
    above(clock() - sent, this.DELAY - 0.5);
  }

  async test_a_conversion_that_outlasts_the_delay_finishes() {
    const held = this.openGate();
    const server = await this.startDraining({ ...UNRESTRICTED });
    const connection = this.start(server, held.document("long"));
    await held.waitStarted("long");
    await server.terminate();
    const sent = clock();

    await waitFor("new connections refused", () => refuses(server), { timeout: this.DELAY + 15 });
    above(clock() - sent, this.DELAY - 0.5);
    equal(await server.exitCode(), null);
    held.release("long");
    const response = await connection.readResponse();
    assertConverted(response);
    equal(new Pdf(response.body).title, "long");
    equal(await server.waitForExit(30), 0);
  }
}

/** Kestrel:Limits:MaxConnectionAge. A client that never reconnects never finds a new server. */
@only("rust", "The .NET server's connections live as long as their clients want.")
export class ConnectionAgeTests extends Case {
  readonly AGE = 3;
  override env = { Kestrel__Limits__MaxConnectionAge: `00:00:0${this.AGE}` };
  override cost = 6;

  async test_an_old_connection_ends_after_a_complete_response() {
    const begun = clock();
    const converting = this.closing(this.server.connect()), asking = this.closing(this.server.connect());
    for (const _ of range(2)) {
      converting.sendRequest("POST", "/convert", jsonHeaders(), BODY);
      const response = await converting.readResponse();
      assertConverted(response);
      asking.sendRequest("GET", "/health/live");
      const other = await asking.readResponse();
      if ((clock() - begun) < (this.AGE * 0.7)) equal([response.header("connection"), other.header("connection")], [null, null]);
    }
    await sleep(this.AGE * 1.5);
    converting.sendRequest("POST", "/convert", jsonHeaders(), BODY);
    asking.sendRequest("GET", "/health/live");
    for (const connection of [converting, asking]) {
      const response = await connection.readResponse();
      equal([response.status, response.header("connection"), response.complete], [200, "close", true], response);
      ok(await connection.closedByServer());
    }
    assertConverted(await this.server.convert("<p>x"));
  }
}
