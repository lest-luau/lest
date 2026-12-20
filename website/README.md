# Website

This site is built with [Docusaurus](https://docusaurus.io/) in docs-only mode.
It consumes the markdown guides in `../docs/` directly, with reading order
defined in `sidebars.ts`.

## Local development

```bash
npm ci
npm run start
```

## Checks and build

```bash
npm run typecheck
npm run build
```

`npm run build` outputs the static site to `build/` and fails on broken links
or anchors (`onBrokenLinks: 'throw'`, `onBrokenAnchors: 'throw'`).

## Deployment

Deployment runs automatically via `.github/workflows/docs.yml` on pushes to
`main` that touch `docs/**`, `website/**`, or the workflow file. It publishes
to GitHub Pages through GitHub Actions rather than `npm run deploy`.
