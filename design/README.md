# Design of the browser subsystem

Check it from the repository root, with exactly this command:

```
sdlint check design --source . --deny-warnings
```

The paths in the design are relative to the repository root, so `--source`
must be that root. A bare `sdlint check` reads the root itself as the model
directory, and running it from inside `design/` resolves the paths against
the wrong directory; both report errors that are not the design's.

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
`findings.lock` holds the findings accepted as known; it is empty, and the
gate below keeps it so: every promise is proven by a test, and what no test
can fail on (GTK widget wiring) is listed as `unsaid`, not promised.

A maintainer who has the tool runs, from the repository root:

```
sdlint check design --source . --deny-warnings
sdlint record design --source . --label "$(git rev-parse --short HEAD)"
```

- The first command is the gate. It fails on any finding, including a place
  whose code changed since it was recorded.
- After reading each changed place against its promise again, the second
  command records the new fingerprints, and the gate passes again.
