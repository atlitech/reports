#!/usr/bin/env bun
// Writes openapi.blood from the Rust server's document, because Blood cannot embed a file. Run it when that one changes.
import { join } from "node:path";

const document = await Bun.file(join(import.meta.dir, "../rust/crates/reports-server/src/openapi.json")).json();
// What only gateway mode has.
delete document.paths["/tenants/{tenantId}"];
delete document.paths["/convert"].post.parameters;
document.tags = document.tags?.filter((tag: { name: string }) => tag.name !== "Tenants");
document.components = { "{schemes}": 0, ...document.components };
document["{security}"] = 0;
const text = JSON.stringify(document).replace('"{schemes}":0,', "{schemes}").replace(',"{security}":0', "{security}");
for (const place of ["{version}", "{server}", "{schemes}", "{security}"])
  if (text.split(place).length !== 2) throw new Error(`${place} is not there once`);
if (text.includes('"##')) throw new Error("The text would end the string.");
await Bun.write(join(import.meta.dir, "openapi.blood"), `/// The OpenAPI document. openapi.ts has written this file.
namespace reports

/// With {version}, {server}, {schemes} and {security} still to be filled in.
pub const OPENAPI: str = r##"${text}"##
`);
