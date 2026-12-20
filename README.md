# flight-deals

Live page: https://arjunr2.github.io/flight-deals/

Finds cheap round-trip fares from a home airport with the SerpApi Google Travel
Explore API, and shows them on a map.

- `cargo run --release` starts the local server on port 8737. It needs the key in
  `data/serpapi_key` or `SERPAPI_KEY`.
- `flight-deals scan` does one scan and writes the static site to `site/`.
  `.github/workflows/scan.yml` runs it every 4 days and publishes to GitHub Pages.
- Settings are in `data/config.json`. Fares are stored in `data/samples.jsonl`.
- `flight-deals site` writes the static site from the stored fares, with no scan.
  The workflow runs it on each push.
