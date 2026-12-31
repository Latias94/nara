# Embedded Fret application registry

Nara exposes the v1 App Kit under `@fret_ui/app` and its SVG icons under `@fret_ui/icons`.
Project documents can import components with `import { Button } from "@fret_ui/app"`.
The package manifest declares the font families, canonical localization catalog, and click cue.

The full upstream registry carries `DataTable` and `DataGrid`, which require the
`fret-table` and `fret-grid` extensions, plus Calendar, DatePicker, and TimePicker, which require
`fret-datetime`. It also carries a gallery that uses the separate
story registry. The embedded index exports the components supported by `fret-base`.

The embedded sources retain the original App Kit exports and use the explicit controller wires,
state defaults, and typed properties of Fret `68f3d4d168`.

The sources use Fret 1 and are available under the accompanying MIT and Apache-2.0 licenses.
[Upstream App Kit](https://github.com/fret-ui/fret/tree/364cc9d56b99ee1f994ab8652cbf97d5542233e4/kits/fret-ui-assets/assets/fret-ui-app)
[Upstream icons](https://github.com/fret-ui/fret/tree/364cc9d56b99ee1f994ab8652cbf97d5542233e4/kits/fret-ui-assets/assets/fret-ui-icons)
