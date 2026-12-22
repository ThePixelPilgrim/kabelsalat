# Design of the browser subsystem

These files describe the browser subsystem of kabelsalat at the level of its
components. That covers:

- shared, named Chromium browsers with ephemeral or persistent profiles;
- the one pane host every group shows;
- each group's home browser and selected page;
- the `kabelsalat browser` commands;
- what survives an exit or a restart.

They do not repeat the specs. They say who owns each fact, who decides what
the person and the agents see, and what each component promises. Each promise
names the spec section that holds its cases.

- `glossary.design` names the facts and outcomes. `actors.design` names who
  is outside the app: the person, an agent and Chromium.
- `decisions.design` lists the decisions of the three browser specs in
  `docs/superpowers/specs/` (2026-12-02 overview, 2026-12-02 persistent
  profiles, 2026-12-11 shared tabs).
- The other `*.design` files hold the components by area: lifecycle,
  processes, disk, panes, homes, persistence, CLI. `rules.design` holds the
  properties that bind several components, such as "nothing automatic deletes
  a persistent profile".
- Every component and promise points at the code with `at "src/…#item"`.
- In `src/`, a comment line starting `// sdlint:` says which file implements
  a component, or which test proves a promise or rule.

The files are checked with a design linter that is not part of this
repository and is not needed to build or test kabelsalat. `places.lock` holds
a fingerprint of the code at each place as of the last review.
`findings.lock` holds the findings accepted as known: promises no test proves
yet, mostly GTK wiring in `src/app.rs`.

A maintainer who has the tool runs, from the repository root:

```
sdlint check design --source . --known
sdlint record design --source . --label "$(git rev-parse --short HEAD)"
sdlint known design --source .
```

- The first command is the gate. It reports only findings that are new or
  gone against `findings.lock`, and places whose code changed since they
  were recorded.
- After reading a changed place against its promise again, the second
  command records the new fingerprints.
- After deciding that the remaining findings are accepted, the third command
  writes them as known.
