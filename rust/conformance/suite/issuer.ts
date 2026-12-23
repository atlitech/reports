/** A small token issuer: OpenID discovery and signing keys over HTTPS, and tokens. */

import { createHash, createHmac, randomBytes } from "node:crypto";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { bindAddress, type Env, RUN, target } from "./server.ts";

type Json = Record<string, unknown>;

const RSA = { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256", modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]) };

const base64url = (data: Buffer | Json) =>
  (Buffer.isBuffer(data) ? data : Buffer.from(JSON.stringify(data))).toString("base64url");

const pem = (label: string, der: Buffer) =>
  `-----BEGIN ${label}-----\n${der.toString("base64").replace(/.{1,64}/g, "$&\n")}-----END ${label}-----\n`;

class SigningKey {
  private constructor(
    readonly id: string,
    readonly publicJwk: Json,
    readonly pair: CryptoKeyPair,
  ) {}

  static async generate() {
    const pair = await crypto.subtle.generateKey(RSA, true, ["sign", "verify"]);
    const { n, e } = await crypto.subtle.exportKey("jwk", pair.publicKey);
    const id = createHash("sha256").update(n!).digest("hex").slice(0, 16);
    return new SigningKey(id, { kty: "RSA", use: "sig", alg: "RS256", kid: id, n, e }, pair);
  }

  async sign(data: Buffer<ArrayBuffer>) {
    return Buffer.from(await crypto.subtle.sign(RSA.name, this.pair.privateKey, data));
  }

  async publicDer() {
    return Buffer.from(await crypto.subtle.exportKey("spki", this.pair.publicKey));
  }

  async privatePem() {
    return pem("PRIVATE KEY", Buffer.from(await crypto.subtle.exportKey("pkcs8", this.pair.privateKey)));
  }
}

// Certificates, in as much of DER as they need.

function der(tag: number, ...parts: (Buffer | string)[]): Buffer<ArrayBuffer> {
  const content = Buffer.concat(parts.map((part) => (typeof part === "string" ? Buffer.from(part, "hex") : part)));
  const length = content.length.toString(16).padStart(content.length < 256 ? 2 : 4, "0");
  const prefix = content.length < 128 ? "" : (0x80 + length.length / 2).toString(16);
  return Buffer.concat([Buffer.from([tag]), Buffer.from(prefix + length, "hex"), content]);
}

const sequence = (...parts: (Buffer | string)[]) => der(0x30, ...parts);
const oid = (hex: string) => der(0x06, hex);
const SHA256_WITH_RSA = sequence(oid("2a864886f70d01010b"), "0500");
const name = (common: string) => sequence(der(0x31, sequence(oid("550403"), der(0x0c, Buffer.from(common)))));
const extension = (id: string, value: Buffer | string) => sequence(oid(id), "0101ff", der(0x04, value));
const time = (days: number) =>
  der(0x17, Buffer.from(new Date(Date.now() + days * 86_400_000).toISOString().replace(/^..|[-:T]|\.\d+/g, "")));

/** A certificate for `key`, signed by `issuer`. */
async function certificate(subject: string, key: SigningKey, issuer: { name: string; key: SigningKey }, extensions: Buffer[]) {
  const body = sequence(
    der(0xa0, "020102"),
    der(0x02, "01", randomBytes(8)),
    SHA256_WITH_RSA,
    name(issuer.name),
    sequence(time(-1), time(2)),
    name(subject),
    await key.publicDer(),
    der(0xa3, sequence(...extensions)),
  );
  return pem("CERTIFICATE", sequence(body, SHA256_WITH_RSA, der(0x03, "00", await issuer.key.sign(body))));
}

async function certificates() {
  const [key, tls] = await Promise.all([SigningKey.generate(), SigningKey.generate()]);
  const authority = { name: "Conformance test CA", key };
  const names = [
    ..."host.docker.internal localhost".split(" ").map((host) => der(0x82, Buffer.from(host))),
    der(0x87, "7f000001"),
  ];
  return {
    // It may sign certificates and revocation lists.
    authority: await certificate(authority.name, key, authority, [
      extension("551d13", "30030101ff"),
      extension("551d0f", "03020106"),
    ]),
    // It is for a server's signatures and key exchange.
    cert: await certificate("issuer", tls, authority, [
      extension("551d13", "3000"),
      extension("551d0f", "030205a0"),
      extension("551d25", sequence(oid("2b06010505070301"))),
      extension("551d11", sequence(...names)),
    ]),
    key: await tls.privatePem(),
  };
}

export class Issuer {
  static readonly AUDIENCE = "reports-api";
  readonly #listener;
  readonly url: string;

  private constructor(
    readonly directory: string,
    tls: { cert: string; key: string },
    readonly key: SigningKey,
    readonly secondKey: SigningKey,
    readonly foreignKey: SigningKey,
  ) {
    this.#listener = Bun.serve({
      port: 0,
      hostname: bindAddress(),
      tls,
      routes: {
        "/.well-known/openid-configuration": () => Response.json({ issuer: this.url, jwks_uri: `${this.url}/keys` }),
        "/keys": () => Response.json({ keys: [this.key.publicJwk, this.secondKey.publicJwk] }),
      },
      fetch: () => new Response(null, { status: 404 }),
    });
    this.url = `https://${target.host}:${this.#listener.port}`;
  }

  static async open() {
    const directory = await mkdtemp(join(tmpdir(), `${RUN}-issuer-`));
    const [{ authority, ...tls }, ...keys] = await Promise.all([
      certificates(),
      SigningKey.generate(),
      SigningKey.generate(),
      SigningKey.generate(),
    ]);
    await Bun.write(join(directory, "ca.pem"), authority);
    return new Issuer(directory, tls, ...keys);
  }

  /** The settings that make a server trust this issuer; mount `mounts` with them. */
  get env(): Env {
    const prefix = "ReportsServer__Authentication__";
    return {
      [`${prefix}Mode`]: "JwtBearer",
      [`${prefix}Jwt__Authority`]: this.url,
      [`${prefix}Jwt__Audience`]: Issuer.AUDIENCE,
      SSL_CERT_FILE: target.inDocker ? "/issuer-ca.pem" : join(this.directory, "ca.pem"),
    };
  }

  get mounts(): [string, string][] {
    return target.inDocker ? [[join(this.directory, "ca.pem"), "/issuer-ca.pem,readonly"]] : [];
  }

  /** The claims of a good token, with changes; null takes one away. */
  claims(changes: Json = {}): Json {
    const now = Math.floor(Date.now() / 1000);
    const claims = {
      iss: this.url,
      aud: Issuer.AUDIENCE,
      sub: "app",
      iat: now - 5,
      nbf: now - 5,
      exp: now + 600,
      roles: ["reports.convert"],
      ...changes,
    };
    return Object.fromEntries(Object.entries(claims).filter(([, value]) => value !== null));
  }

  async token(changes: Json = {}, { key = this.key, header = {} }: { key?: SigningKey; header?: Json } = {}) {
    const unsigned = `${base64url({ alg: "RS256", typ: "JWT", kid: key.id, ...header })}.${base64url(this.claims(changes))}`;
    return `${unsigned}.${base64url(await key.sign(Buffer.from(unsigned)))}`;
  }

  unsignedToken() {
    return `${base64url({ alg: "none", typ: "JWT" })}.${base64url(this.claims())}.`;
  }

  /** An HS256 token whose secret is the RSA public key, which a careless validator accepts. */
  async tokenSignedWithThePublicKey() {
    const unsigned = `${base64url({ alg: "HS256", typ: "JWT", kid: this.key.id })}.${base64url(this.claims())}`;
    const secret = pem("PUBLIC KEY", await this.key.publicDer());
    return `${unsigned}.${createHmac("sha256", secret).update(unsigned).digest("base64url")}`;
  }

  /** Answers nobody any more. */
  async silence() {
    await this.#listener.stop(true);
  }

  async close() {
    await this.silence();
    await rm(this.directory, { recursive: true, force: true });
  }
}
