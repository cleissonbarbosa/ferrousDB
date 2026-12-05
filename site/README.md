# FerrousDB website

Build the static site from the repository root with the Rust `wasm32-unknown-unknown`
target installed.

```sh
rustup target add wasm32-unknown-unknown
bash site/build.sh
python3 -m http.server 8000 --directory target/github-pages
```

Open `http://localhost:8000/`. **Try FerrousDB** fetches the same WebAssembly
build as the npm package. The demo seeds a database in memory, previews a row
update and reads the saved role back from the engine.

To publish, select **GitHub Actions** under the repository’s **Settings → Pages →
Build and deployment → Source**. The Pages workflow builds from `main` and uploads
`target/github-pages`. The site uses relative asset URLs so it works at the
default project address, `https://cleissonbarbosa.github.io/ferrousDB/`.
