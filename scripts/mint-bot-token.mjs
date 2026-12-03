// Mint a GitHub App installation token (1 h lifetime) for use in CI.
//
// Self-contained: node:crypto + global fetch only (Node >= 18, the GitHub
// Actions runner default). Inputs come from the environment so the
// workflow stays the only place that knows the values:
//   APP_ID            the GitHub App id
//   APP_PEM           the App private key (PEM)
//   INSTALLATION_ID   the installation id for THIS repository
//
// The token is written to stdout (and nowhere else); errors go to stderr.
// Used by .github/workflows/release-please.yml so the release pipeline
// acts as the ripmav-bot app instead of the workflow's GITHUB_TOKEN
// (github-actions[bot]): events created by github-actions[bot] are queued
// for manual admin approval in public repos (GitHub's self-trigger
// protection), app-created events are not — this is what makes the
// release pipeline approval-free (tag push fires push:tags, release-PR
// CI runs unattended).
import { createSign } from "node:crypto";

const appId = process.env.APP_ID;
const pem = process.env.APP_PEM;
const installationId = process.env.INSTALLATION_ID;
for (const [name, value] of [
  ["APP_ID", appId],
  ["APP_PEM", pem],
  ["INSTALLATION_ID", installationId],
]) {
  if (!value) {
    console.error(`missing env: ${name}`);
    process.exit(1);
  }
}

// JWT (RS256): iss = app id, iat = now-10 (clock skew), exp = now+520.
const header = Buffer.from(
  JSON.stringify({ alg: "RS256", typ: "JWT" }),
).toString("base64url");
const now = Math.floor(Date.now() / 1000);
const payload = Buffer.from(
  JSON.stringify({ iat: now - 10, exp: now + 520, iss: appId }),
).toString("base64url");
const signature = createSign("RSA-SHA256")
  .update(`${header}.${payload}`)
  .sign(pem)
  .toString("base64url");
const jwt = `${header}.${payload}.${signature}`;

// Exchange the JWT for an installation token.
const res = await fetch(
  `https://api.github.com/app/installations/${installationId}/access_tokens`,
  {
    method: "POST",
    headers: {
      Authorization: `Bearer ${jwt}`,
      Accept: "application/vnd.github+json",
    },
  },
);
if (!res.ok) {
  console.error(`mint failed: HTTP ${res.status}: ${(await res.text()).slice(0, 300)}`);
  process.exit(1);
}
const { token, expires_at } = await res.json();
if (!token) {
  console.error("mint failed: no token in response");
  process.exit(1);
}
console.error(`token minted (expires ${expires_at})`);
process.stdout.write(`${token}\n`);
