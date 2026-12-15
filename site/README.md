# Documentation site

The site at <https://nerden.de/bruh/>: the GitHub Pages project site of this
repository, under the custom domain of the `birdayz.github.io` user site.

`build.py` renders `README.md` (install, quick start, script mode), `docs/guide.md`,
`docs/web.md` and `docs/compute.md` into `target/site/bruh`, with a landing page
(`home.html`) and a local search index. Links to anything else point at GitHub.
Colours and type follow the web UI; see [the brand assets](../assets/brand/README.md).

```sh
uv run --locked --project site site/build.py   # build target/site/bruh
uv run --locked --project site site/test.py    # build, then check every local link and fragment
python3 -m http.server -d target/site/bruh     # preview on http://localhost:8000
```

`.github/workflows/pages.yml` builds and deploys on every push to `main` that
touches the site, the brand, the README or the published docs.

Fonts: Geist and Newsreader (SIL Open Font License, `fonts/`). Icons: Lucide
(ISC, `icons/LICENSE`).
