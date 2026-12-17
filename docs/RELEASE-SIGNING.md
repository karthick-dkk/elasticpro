# Release signing and verification

How an ElasticPro release is signed, how to verify it before running anything, and how the
release owner manages the optional minisign key. Applies from 0.3.113 (CIS F01, SOC 2 S6/S7).
Releases before 0.3.113 carry `SHA256SUMS.txt` only, unsigned.

## What a release carries

Every tag push `vX.Y.Z` publishes, from `.github/workflows/build.yml` and `docker.yml`.
**Releases must be tagged `v<version>`**: deploy.sh and install.sh fetch only
`/releases/download/v<version>/` and accept only a signature made at `refs/tags/v<version>`. A tag
without the `v` still starts both workflows (so it is not silently ignored) and their version job
fails it, saying so; delete it and push the `v` tag.

| Asset | What it is |
|---|---|
| `elasticpro-deploy-X.Y.Z.tar.gz` | the deploy bundle: the tracked `deploy/` tree (`git archive <tag> deploy`), top directory `deploy/`, regular files and directories only (no links). `secrets/`, `tls/`, `ssh/` and `config/` hold only empty `.gitkeep` placeholders; the build fails if anything else is committed there. `install.sh` installs from it. Reproducible: `tools/ci/deploy-bundle.sh`. |
| `deploy.sh`, `docker-compose.yml`, `nginx.conf` | the upgrade tool, the compose file and `deploy/nginx/nginx.conf` on their own: what `deploy.sh --upgrade` takes from the target release. The release job checks each equals the bundle's copy. |
| `install.sh` | the hosted-stack installer (`tools/install.sh`) |
| `elasticpro-zabbix-modules-X.Y.Z.tar.gz` (+ `.sha256`), `zabbix-modules-install.sh` | the Zabbix frontend modules and their installer |
| `sbom-elasticpro-{core,nginx,redis}-X.Y.Z.spdx.json` | SPDX SBOM of each published image, taken from the image by digest |
| `SHA256SUMS.txt` | SHA-256 of every asset above, `sha256sum -c` format |
| `SHA256SUMS.txt.bundle` | Sigstore bundle: signature, certificate and transparency-log proof (verifies offline) |
| `SHA256SUMS.txt.sig`, `SHA256SUMS.txt.pem` | the same signature and its Fulcio certificate as separate files |
| `SHA256SUMS.txt.minisig` | only when the release owner has set up the minisign key (below) |

`SHA256SUMS.txt` lists every asset above by these exact names. A signed-era list (0.3.113 and
later) that does not name `elasticpro-deploy-X.Y.Z.tar.gz` is refused by deploy.sh.

The release is created as a **draft**. The release job (`tools/ci/release-sums.sh`) computes
`SHA256SUMS.txt` from the files this workflow run built (workflow artifacts) and the SBOMs it
made from signature-verified image digests, never from what the release happens to hold. It
then compares the draft with them, byte for byte, and fails on a missing, extra or different
file. It verifies its own signature with the command below, attaches it, and only then
publishes the release. A release that fails any of this stays a draft, which `deploy.sh
--upgrade` never sees.

The three images (`karthickdk02/elasticpro-core`, `-nginx`, `-redis`) are:

- scanned with Trivy before a tag moves (HIGH/CRITICAL fails the publish; accepted findings
  are in `.github/trivy/ignore.yaml` and `docs/RISK-REGISTER.md`);
- built with BuildKit provenance (`mode=max`) and an SBOM attestation inside the image index;
- signed with cosign keyless by digest;
- attested with a GitHub artifact attestation (SLSA build provenance), stored in the registry
  and on the repository's Attestations page.

## Keyless signing: how it works

No long-lived signing key exists. The workflow asks GitHub for an OIDC token. Sigstore's
Fulcio CA issues a short-lived certificate whose subject is the workflow file at the tag:

```
https://github.com/karthick-dkk/elasticpro/.github/workflows/build.yml@refs/tags/vX.Y.Z
```

The checksums are signed only by a job running on the **tag push**: the release job refuses any
other trigger, so a `workflow_dispatch` run never signs a release.

deploy.sh and install.sh accept exactly this identity pattern, with the issuer
`https://token.actions.githubusercontent.com`:

```
^https://github\.com/karthick-dkk/elasticpro/\.github/workflows/build\.yml@refs/tags/vX\.Y\.Z$
```

That is: this repository, its release workflow file `build.yml` (where the signature is made),
at the `v` tag of the version being installed. A signature made by any other workflow file in the
repository is refused. The release job verifies its own signature against this pattern before
uploading it.

The certificate issuer is `https://token.actions.githubusercontent.com`. The signature is
recorded in the public Rekor transparency log. To forge a signature, an attacker would have
to run code in this repository's release workflow on a release tag. That is controlled by
branch protection, tag protection and who can push tags (see docs/ORG-EVIDENCE.md, "GitHub
settings to export").

Images are signed the same way. The identity is `.github/workflows/docker.yml@refs/tags/vX.Y.Z`.

## Verify a release (consumers)

Install cosign (v2.4 or later) from https://github.com/sigstore/cosign/releases. Then, in an
empty directory:

```bash
V=0.3.113
base=https://github.com/karthick-dkk/elasticpro/releases/download/v$V
for f in SHA256SUMS.txt SHA256SUMS.txt.bundle install.sh "elasticpro-deploy-$V.tar.gz"; do
  curl -fsSLO "$base/$f"
done

# 1. The checksum list is the one this repository's release workflow signed for this tag
#    (the same check deploy.sh and install.sh make).
cosign verify-blob \
  --bundle SHA256SUMS.txt.bundle \
  --certificate-identity-regexp "^https://github\.com/karthick-dkk/elasticpro/\.github/workflows/build\.yml@refs/tags/v${V//./\\.}\$" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  SHA256SUMS.txt
# -> Verified OK
#    The same without a pattern:
#    --certificate-identity "https://github.com/karthick-dkk/elasticpro/.github/workflows/build.yml@refs/tags/v$V"

# 2. The files you downloaded are the ones in that list.
sha256sum --ignore-missing -c SHA256SUMS.txt
```

Then install from the verified bundle, never from a raw URL:

```bash
tar -xzf "elasticpro-deploy-$V.tar.gz"     # -> deploy/
```

The bundle is reproducible. To check it against the source, rebuild it from the tag and
compare (same GNU gzip):

```bash
git clone https://github.com/karthick-dkk/elasticpro && cd elasticpro && git checkout "v$V"
tools/ci/deploy-bundle.sh "$V" /tmp/rebuilt
grep " elasticpro-deploy-$V.tar.gz\$" ../SHA256SUMS.txt; sha256sum /tmp/rebuilt/*.tar.gz   # same hash
```

Run `install.sh` only after both steps pass. The same check works with the separate
signature and certificate:

```bash
cosign verify-blob --signature SHA256SUMS.txt.sig --certificate SHA256SUMS.txt.pem \
  --certificate-identity-regexp "^https://github\.com/karthick-dkk/elasticpro/\.github/workflows/build\.yml@refs/tags/v${V//./\\.}\$" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com SHA256SUMS.txt
```

### What deploy.sh and install.sh do (0.3.113)

From 0.3.113 they refuse every install and upgrade unless the target release carries exactly
this:

- `SHA256SUMS.txt`, and `SHA256SUMS.txt.bundle` verifying against it with the identity pattern
  `^https://github\.com/karthick-dkk/elasticpro/\.github/workflows/build\.yml@refs/tags/v<version>$`
  (dots escaped) and issuer `https://token.actions.githubusercontent.com`. cosign must be
  installed; a signed-era release (0.3.113 or later) whose signature is missing or does not
  verify is refused;
- a list that names `elasticpro-deploy-<version>.tar.gz`;
- for `tools/install.sh`: that bundle, matching the list, every entry under `deploy/`, no `..`,
  no links or special files. It is checked before anything is unpacked, and nothing else is
  taken from the network;
- for `deploy.sh --upgrade`: the release's `deploy.sh`, `docker-compose.yml` and `nginx.conf`,
  each matching the list.

They also accept `.sig` + `.pem` in place of the bundle, and `SHA256SUMS.txt.minisig` when
minisign is installed and `deploy/release-signing.pub` holds a real key. `--allow-unverified`
overrides a refusal and says so. The release job (`tools/ci/release-sums.sh`) asserts each of
these before it signs.

The pattern names `build.yml`, the one workflow that signs `SHA256SUMS.txt`: another workflow
file in this repository running at the same tag cannot produce a signature the installers take.
Only a tag push signs, and branch and tag protection decide who can push a tag and what its
workflows run (docs/ORG-EVIDENCE.md).

### Image tags are not verified at pull time (known gap)

What the signature above covers is the **files** of a release: `deploy.sh`, the compose file,
`nginx.conf`, the deploy bundle, the module archive. The **images** are signed too (below), but
neither deploy.sh nor install.sh checks an image signature before it runs: the compose file and
`.env` name images by **tag** (`karthickdk02/elasticpro-core:X.Y.Z`), and Docker pulls whatever
that tag points to on Docker Hub at that moment. Whoever can push to that Docker Hub namespace
could therefore move a released tag to another image, and an upgrade would run it.

Mitigations in place, and the one still owed:

- Trivy scans every image by digest before a tag moves (HIGH/CRITICAL stops the publish), and
  each release lists an SBOM per image, made from the digest whose signature the release job
  verified, and `SHA256SUMS.txt` (signed) lists those SBOMs.
- docker.yml refuses a manual (`workflow_dispatch`) run for a version that already has a release
  tag: the workflow cannot overwrite a released version's images after the release was signed
  (pre-releases, which never move `:latest`, excepted). A failed publish is re-run from the tag's
  own run, which builds the tag's commit.
- Anyone can check an image against its signature before running it (Verify an image, below),
  and pin `ELASTICPRO_IMAGE` (and the nginx and Redis image keys) in `.env` to `image@sha256:<digest>`.
- **Owed, by the release owner:** turn on **tag immutability** for the three repositories on
  Docker Hub (`elasticpro-core`, `elasticpro-nginx`, `elasticpro-redis`; repository settings), so
  a version tag, once pushed, cannot be moved by anyone — `:latest` excepted, which must stay
  mutable. Until then the gap above is open. Digest-pinning the shipped compose file, or image
  verification in deploy.sh, would close it in the product itself; neither is done yet.

### Verify an image

Verify by digest, and bind the signature to the repository and version. The same workflow
signs all three images, so the signer identity alone does not prove a signature was made for
the image in front of you. The `image=` and `version=` annotations and the signed
`docker-reference` do.

```bash
V=0.3.113
R=karthickdk02/elasticpro-core
D=$(docker buildx imagetools inspect "$R:$V" --format '{{json .Manifest}}' | jq -r .digest)
cosign verify "$R@$D" \
  --certificate-identity "https://github.com/karthick-dkk/elasticpro/.github/workflows/docker.yml@refs/tags/v$V" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  -a "image=$R" -a "version=$V" \
| jq -e --arg r "index.docker.io/$R" --arg d "$D" \
    'all(.[]; .critical.identity."docker-reference" == $r and .critical.image."docker-manifest-digest" == $d)'
# -> true. Then pin the stack to "$R@$D" (ELASTICPRO_IMAGE in .env).

# GitHub attestation (needs the gh CLI):
gh attestation verify oci://index.docker.io/karthickdk02/elasticpro-core:$V --repo karthick-dkk/elasticpro

# The SBOM and provenance BuildKit attached to the image:
docker buildx imagetools inspect karthickdk02/elasticpro-core:$V --format '{{ json .SBOM }}'
docker buildx imagetools inspect karthickdk02/elasticpro-core:$V --format '{{ json .Provenance }}'
```

Replace `elasticpro-core` with `elasticpro-nginx` or `elasticpro-redis` for the other two.
This is the exact check the release job makes before it builds the SBOMs (`build.yml`, "wait
for the three images"). An installer that verifies images (deploy.sh, if it adds image
verification) should run the same command: identity pinned to
`docker.yml@refs/tags/v<version>`, the two annotations, and the `docker-reference` and digest
comparison.
For a hosted stack the operator can pin `ELASTICPRO_IMAGE` in `.env` to `image@sha256:<digest>`
once verified.

The core is always built by `docker.yml` on the tag (one native runner per architecture). The
image `images.yml` builds on a release pull request is only built and scanned there, never
reused for the release: it is found by a mutable tag and built by a workflow the pull request
can edit, so it cannot be signed as a release. Each architecture is attested in the job that
built it, and the joined index is attested and signed in the same run, by the digest computed
from the bytes that were checked (`tools/ci/verify-index.sh`), never by "whatever the tag
points to".

## The minisign path (optional; release owner)

Some consumers cannot use Sigstore, for example on air-gapped hosts or where policy forbids a
transparency-log lookup. For them the release can also carry a minisign signature, made with a
key the release owner holds.

`deploy/release-signing.pub` ships as a **placeholder**: it starts with
`untrusted comment: PLACEHOLDER` and deploy.sh never treats it as a key. Until the release owner
replaces it, the minisign path is off and the cosign path is the signature.

To switch it on (once, by the release owner):

1. On an offline or trusted workstation, create a key pair for CI use (no password, because CI
   cannot type one; protect it as a secret instead):

   ```bash
   minisign -G -W -p elasticpro-release.pub -s elasticpro-release.key
   ```

2. Store `elasticpro-release.key` in the repository secret `MINISIGN_SECRET_KEY`
   (Settings → Secrets and variables → Actions). Paste the whole file.
3. Keep an offline backup of the secret key in the organisation's password manager or HSM
   escrow, per the key-management policy (docs/ORG-EVIDENCE.md).
4. Replace `deploy/release-signing.pub` with `elasticpro-release.pub` in a reviewed pull
   request. From the next tag on, the release job writes `SHA256SUMS.txt.minisig`, and
   deploy.sh/install.sh verify it.
5. Verify by hand with:

   ```bash
   minisign -Vm SHA256SUMS.txt -x SHA256SUMS.txt.minisig -p release-signing.pub
   ```

Rotation:
- Make a new pair and update the secret and `release-signing.pub` in the same pull request.
- Note the date in the key-management record.
- Releases signed with the old key still verify against the `release-signing.pub` of their own tag.

Compromise:
- Delete the secret.
- Publish a security advisory naming the affected tags.
- Rotate the key as above. Sigstore signatures are unaffected.

## Moving a pinned tool

Dependabot moves GitHub Actions (SHA plus tag comment), Cargo crates, base-image digests and the
test-only npm tree.

These are pinned by hand and move only in a reviewed pull request:
- the Trivy image (`tools/ci/trivy.sh`);
- the gitleaks image (`.github/workflows/security.yml`);
- cargo-deny and cargo-about (`security.yml`; cargo-about also in `tools/ci/notice.sh`);
- cosign (`cosign-release` in `build.yml` and `docker.yml`).

To move one:
1. Resolve the new digest in Docker: `docker buildx imagetools inspect <image>:<tag>`.
2. Replace both the tag and the digest.
3. For cargo-about, run `tools/ci/notice.sh` and commit `NOTICE` with it.

## Untested until CI runs

The signing, attestation, SBOM and release-asset steps are new in 0.3.113. They were checked
with actionlint and by reading, not run: they only run on a release tag. The first tag after
merge is the test. If any step fails, the release job fails loudly and names the step.
