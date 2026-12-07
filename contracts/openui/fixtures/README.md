# OpenUI golden fixtures (GUI-06)

Committed OpenUI Lang sources that pin the rendered interface shapes for
the approved registry (currently 1.1.0,
`sha256:b2384298b7710a88faa22b5dafc480dad2c1079419697b0ef0e080cd5a9b44b8`):

- `dashboard.openui` — metrics, chart, table, tabs, and a backend action.
- `table.openui` — filterable/exportable table.
- `form.openui` — callout plus schema-driven form.

Both sides of the contract test against these files:

- Rust: `crates/ishtar-openui/tests/golden_fixtures.rs` validates each
  fixture with `validate_response` and pins the registry hash.
- Web: `apps/web/src/features/openui/golden.test.tsx` renders each fixture
  through `GenerativeMessage` and snapshots the interactive DOM under
  `apps/web/src/features/openui/__snapshots__/`. Chart snapshots target the
  chart container/`figcaption`, never canvas pixels.

## Updating a golden snapshot

1. Make the intended registry/component change and run
   `pnpm openui:export` if the registry itself changed (bump
   `REGISTRY_VERSION` and `REGISTRY_HASH` per the GUI-01 protocol).
2. Regenerate snapshots:
   `pnpm --filter web test golden -u`
3. Review the snapshot diff like code: every changed line must be an
   intended rendering change. Commit fixture, snapshot, and registry
   contract changes together.
