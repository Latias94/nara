# Embedded Fret application registry

Nara exposes the App Kit index, hostless components, and themes under `@fret-ui/app/`.
The shared `@fret-ui/icons/index.fret` module supplies vector paths used by these components.
Import `@fret-ui/app/index.fret` and a palette such as `@fret-ui/app/themes/light.fret`.
Themes use font-family names resolved by the game, and cue names are resolved by the host.

The full upstream registry carries `DataTable` and `DataGrid`, which require the
`fret-table` and `fret-grid` extensions, plus Calendar, DatePicker, and TimePicker, which require
`fret-datetime`. It also carries a gallery that uses the separate
story registry. The embedded index exports the components supported by `fret-base`.

The sources use Fret 1 and are available under the accompanying MIT and Apache-2.0 licenses.
[Upstream App Kit](https://github.com/Latias94/fret/tree/67a3b7a0eb0f47df4bad62a210c814cd2853d947/kits/fret-ui-assets/assets/fret-ui-app)
[Upstream icons](https://github.com/Latias94/fret/tree/67a3b7a0eb0f47df4bad62a210c814cd2853d947/kits/fret-ui-assets/assets/fret-ui-icons)
