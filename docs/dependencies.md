# Dependency maintenance

Dependabot proposes weekly GitHub Actions, NuGet (including CSharpier), .NET SDK, and devcontainer
updates. The production server/provisioner base-image digests are checked daily. Minor/patch
updates to related Microsoft, Azure, OpenTelemetry, and example Aspire packages are grouped;
other major upgrades remain separate PRs. Reviewers approve updates after `Dependency validation`
passes; updates are not automatically approved or merged.

The root NuGet job follows the solution and central package file. The Aspire 17 hosting packages,
AppHost, .NET project integration, and testing packages advance together. Keep the Azure publish
workflow's CLI pin aligned with that release. Microsoft framework packages and the .NET SDK stay
on their current major until a coordinated migration. A daily NuGet audit checks direct and
transitive vulnerabilities, including dependencies selected by Aspire.

Custom downloads are checked by `Custom dependency updates` weekly (or manually):

- Tailwind: stable v4 only; downloads and verifies every supported platform against the upstream
  checksum list, then changes both defaults and all pinned checksums together.
- kind: stable releases in its current major; verifies the Linux amd64 binary against its checksum,
  then updates `.github/dependency-pins.json`. The server's Kubernetes smoke test uses that pin.
- Seccomp: follows the `moby/profiles` seccomp tags, pins the resolved commit and content digest,
  regenerates the policy using our existing invariants, and opens a PR for security-policy review.
- Gotenberg: stable releases within the benchmark's major and digest-only rebuilds; opens its own
  PR so a reviewer can assess changes to the benchmark comparison baseline.

Chrome has its existing daily updater. Custom and Chrome PRs use the automation GitHub App
(`AUTOMATION_APP_CLIENT_ID` variable, `AUTOMATION_APP_PRIVATE_KEY` secret, Contents and Pull requests
write permissions) so PR checks run. Missing credentials fail the workflow. No workflow-writing
permission is needed: kind's pins live in JSON. Custom updater dry runs read upstream releases and
validate available updates without editing files or opening PRs. Closing a custom PR rejects that
exact diff; a newer update can produce another PR. Actions failures and Dependabot alerts should
be included in the maintainers' GitHub notification subscriptions.

Every PR reports both required checks. Formatting, workflow linting and the Python tests always
run. PRs limited to the root README, Markdown under `docs/`, or the maintenance files listed in
`.github/scripts/dependency-paths.py` skip application builds. Changes to shared CI logic and
package READMEs still get normal checks. Renames count both paths. On pushes to `main` the .NET
build, tests, packaging, Azure publish and three Tailwind consumer platforms always run.
`Dependency validation` rejects a failed job or any selected job that was skipped.

For Tailwind validation, Linux builds a portable .NET test module alongside the package job.
Windows, macOS and Linux download both artifacts from the same run. Each platform discovers
its tests from the module and runs four isolated groups. Consumer applications still build
and publish on each platform, with browser checks on Linux. Release smoke tests build their
own harness as part of the release workflow.

The path selector schedules server, Aspire, provisioner, devcontainer and benchmark checks for
their inputs. On a PR with Rust checks, Aspire loads the tested amd64 image. Each architecture
starts conformance as soon as its image is ready. Kubernetes creates a disposable kind cluster
while the image builds and verifies the digest of this run's amd64 artifact before loading it.
Local validation still takes a Docker image name. Rust engine tests use separate runners for
WebSocket and pipe on each architecture. Only the WebSocket jobs save the shared build cache.

A new commit supersedes earlier validation runs on the same PR. Each day the default branch's
cache cleanup workflow checks the status of PRs with merge-ref caches and deletes only those
for closed PRs. It runs without checking out the PR or executing any of its code.

Merging approved browser or base-image digest changes triggers `Refresh released images`.
It rebuilds released application source with those pins, rejecting changes to base-image names
or tags. It tests each architecture before moving any tag. Every built artifact gets a distinct
immutable `-image<hash>` tag; existing Chrome-only immutable tags are left untouched. Mutable
version/major-minor/latest tags move only when they still point at the image selected for refresh.
The provisioner enters this lifecycle with the first release containing its publishing workflow.
Dependency PRs and refreshes do not deploy running containers: consumers pull the refreshed image
or roll their provisioned renderer disk images forward through their normal rollout procedure.

Local checks:

```sh
python3 -m unittest discover -s .github/tests -v
actionlint
shellcheck .github/scripts/server-image.sh .github/scripts/open-dependency-pr.sh
python3 .github/scripts/dependency-updates.py tailwind  # read-only; also kind/seccomp/gotenberg
```
