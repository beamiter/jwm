# JWM UI development

Treat the shared component system as long-term infrastructure for the desktop
shell and built-in apps. For UI changes, start with the
[component ownership guide](docs/architecture.md#shared-ui-components).

- Reuse or extend the existing control before adding a feature-local version.
  Keep reusable state, actions and style decisions in the shared layer.
- Keep rendering and platform integration in the owning toolkit or backend.
  Preserve explicit user overrides and accessibility behavior.
- Migrate existing controls as their features change. Keep unrelated screens
  out of scope. Check the [UI validation guidance](CONTRIBUTING.md#ui-changes)
  for the affected consumers.

# JWM testing

Run JWM tests locally on the user's machine. This project overrides the
general DSW test preference.
