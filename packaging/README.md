# Making a release

[release.yml](../.github/workflows/release.yml) builds everything that people
install. The scripts in this folder are what it runs.

## Steps

1. Set the version with `make bump VERSION=0.1.0`
   ([bump-version.sh](bump-version.sh)). It writes it in `Cargo.toml`, `gui/Cargo.toml`,
   the npm and Python packages and the four lock files, and then checks them as CI
   reads them. `make version-check` only checks. Do not edit the version by hand: a
   lock file that is left behind fails every job that runs `cargo` with `--locked`.
2. In `CHANGELOG.md`, move the release notes into a `## <version>` heading (e.g.
   `## 0.1.0 — 2026-12-06`). A pre-release, such as `0.1.0-rc.1`, may leave them under
   `Unreleased`.
3. Rehearse it: run **Release** by hand from the Actions tab of GitHub. Everything is
   built and tested and nothing is published.
4. Push the commit, then the tag, which has to be `v` and the version:

   ```sh
   git tag v0.1.0
   git push origin v0.1.0
   ```

The tag runs the tests, builds, and publishes only if all of it worked. The release
stays a draft until every file is in it. A version with a `-` is marked as a
pre-release and does not become `latest`: the container image has only its version,
and the npm package is published as `next`. It is sent to crates.io and PyPI as any
other, where `cargo` and `pip` give a pre-release only to who asks for it.

If a run fails before the release is published, run it again from the Actions tab.
To change the code, delete the tag and push it again, or use a new version.

## What comes out

| What | Linux | macOS | Windows |
|------|-------|-------|---------|
| Shell | `.tar.gz` (static), `.deb`, `.rpm` | `.tar.gz` | `.zip` |
| GUI | `.tar.gz` (glibc 2.34 or newer), `.deb`, `.rpm` | `.dmg` for both processors | `.zip` |

All for x86-64 and ARM64. Also `SHA256SUMS`, an up-to-date Homebrew formula
`ferrousdb.rb`, the container image `ghcr.io/cleissonbarbosa/ferrousdb` and, when
turned on, the 7 workspace crates on crates.io, `@ferrousdb/wasm` on npm, and
`ferrousdb` on PyPI. Publishing a release also triggers GitHub Pages (`pages.yml`)
to rebuild and redeploy the website with the new version and WASM build.

## Once, by hand

- **Container image**: if GitHub makes it private on the first release, make it public
  in the settings of the package.
- **crates.io**: publish the first version with `cargo publish`. Then, in the settings
  of the crate, add a trusted publisher: this repository, the workflow `release.yml`
  and the environment `crates-io`. Last, set the variable `PUBLISH_CRATE` of the
  repository to `true`. A version that was published cannot be removed, only yanked.
- **Signatures**: no file is signed with a certificate, so macOS and Windows warn
  about the GUI when it is first opened.
- **Homebrew**: every GitHub release automatically generates and attaches an up-to-date
  `ferrousdb.rb` (using [homebrew/update-formula.sh](homebrew/update-formula.sh) from
  `SHA256SUMS`), served at
  `https://github.com/cleissonbarbosa/FerrousDB/releases/latest/download/ferrousdb.rb`.
  To also auto-push `Formula/ferrousdb.rb` to `cleissonbarbosa/homebrew-tap` on stable
  releases, create that repository, add a write PAT as `HOMEBREW_TAP_TOKEN` in the
  `homebrew` environment, and set the repository variable `PUBLISH_HOMEBREW` to `true`.
  Locally you can also run `packaging/homebrew/update-formula.sh VERSION SHA256SUMS`.
- **Installers**: [install.sh](install.sh) and the `cargo-binstall` metadata of
  `crates/ferrous-cli/Cargo.toml` look for the archives by the names that `release.yml`
  gives them, `ferrousdb-VERSION-TARGET.tar.gz` (`.zip` on Windows) under the tag
  `vVERSION`, and for the shell in a folder of the same name. If those names change, change
  them too.

## Here, on Linux

With Docker, without publishing anything:

```sh
packaging/linux/build-gui.sh                                   # gui/target/release/ferrousdb-gui
packaging/linux/build-packages.sh 0.1.0 amd64 dist             # from the files in stage/
packaging/linux/test-packages.sh 0.1.0 dist                    # installs them on clean systems
```

`stage/` holds `ferrousdb`, `ferrousdb-gui` and the pages that `cargo about` makes of
the licenses, as in the workflow.
