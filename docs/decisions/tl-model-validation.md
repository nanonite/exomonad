# TL model validation at init

## Decision

`exomonad init` does not validate the `tl` role's harness, model, or effort
against the committed OpenCode per-version table. The TL route resolved from
`root_agent_type`/`model` (and `[opencode].tl_model` for an OpenCode root)
stays part of the accepted role-routing identity and is logged and exported as
provenance, but it is not a launch route. The programmatic TL controller
resolves its own `roles.tl.allow[0]` route at startup, so the controller
startup preflight remains the owner of validating the route it actually
launches. This issue adds no new table lookup there either.

## Context

- `init_model_validation_targets` catalog-validates an OpenCode worker route and
  the reviewer (through the harness-aware validator for its configured
  harness). It does not include TL.
- `root_agent_type` is legacy compatibility only. The Python TL controller does
  not read `EXOMONAD_TL_MODEL`; it calls
  `tl_loop.rlm.tl_judgment.build_tl_model_choice`, which selects the model from
  `roles.tl.allow[0]` and refuses startup when that route cannot be resolved.
- #1395 already excluded TL from init's harness-policy check for the same
  reason: `roles.tl.allow` is validated by `tl_loop` startup.
- The committed OpenCode table exists to validate the OpenCode CLI routes init
  launches. A TL judgment call runs `opencode run --standalone -m <id>` without
  an effort variant, and `roles.tl` has no effort setting, so the table's
  effort dimension does not apply to TL.

## Why not in init

- Validating the config TL route would validate an unselected route. A
  disagreement between that legacy route and the running controller would fail
  init even though the controller never launches it.
- It would add an OpenCode version probe and table lookup for a route the
  controller does not use, after #1358 deliberately removed the cold-start
  catalog probe from init.
- Worker and reviewer catalog validation and the configured harness-policy
  check remain unchanged; nothing that currently fails is weakened.

## Why not in the controller startup preflight now

- `build_tl_model_choice` already fails closed when `roles.tl` has no allow
  entry, when an entry cannot be parsed, when a bare harness has no catalog
  model, and when the harness backend cannot start. The first bounded judgment
  refuses if the selected model is unusable.
- The per-version table is a Rust-embedded asset keyed by the detected OpenCode
  CLI version. The Python controller package has no access to it without
  duplicating version detection and table ownership. That shared catalog work
  belongs to #1302 and #1310, which also require that discovery must not refuse
  unrelated or unselected harnesses.
- Revisit this decision when #1302/#1310 expose a shared catalog to the
  controller. At that point the controller can validate only the route
  `build_tl_model_choice` selected, not the legacy config route.

## Consequences and tests

- `init_validates_exactly_the_head_role_harness_pairs` pins that an OpenCode TL
  route adds no validation target.
- `init_does_not_catalog_validate_the_legacy_tl_route` pins that even a
  configured OpenCode TL model and effort that the committed table does not
  contain produce no TL target, while the worker and reviewer targets remain.
- `init_harness_policy_does_not_check_the_tl_route` pins that a `roles.tl`
  allow list that disagrees with the legacy config route does not fail init.
- Limitation: until the shared catalog work lands, an invalid OpenCode TL model
  is reported by the controller when it first needs a TL judgment, not by
  init. The route is still logged at init and accepted into the configuration
  identity.
