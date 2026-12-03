# Third-Party Notices

Device HUB bundles or derives from the following third-party works.

## Vendored code

| Package | Copyright | License | Notes |
| --- | --- | --- | --- |
| `vendor/gpui-pre`, `vendor/gpui-pre-windows` | Zed Industries | Apache-2.0 (`LICENSE-APACHE` in each source dir; `licenses/gpui-pre*-LICENSE-APACHE` in Windows packages) | GPUI fork with a GPU backdrop-filter patch; see `vendor/README.md` in the source tree |
| Shader material adapted from gpui-liquid-glass | 1234igor | MIT (`licenses/gpui-liquid-glass-LICENSE-MIT`) | DirectX adaptation of revision `c002c4d3758f934fdfaf173e8214a24eb65a05cd` |

## Bundled fonts (`crates/device-hub/fonts/`)

All embedded into `device-hub.exe` at build time.

| Font | Copyright | License |
| --- | --- | --- |
| Geist | The Geist Project Authors | SIL OFL 1.1 (`licenses/Geist-OFL.txt`) |
| IBM Plex Sans JP | IBM Corp. | SIL OFL 1.1 (`licenses/IBMPlexSansJP-OFL.txt`) |
| Zen Maru Gothic | The Zen Maru Gothic Authors | SIL OFL 1.1 (`licenses/ZenMaruGothic-OFL.txt`) |

## Icons

The UI includes SVG paths derived from [Lucide](https://lucide.dev) (ISC,
with MIT terms for icons derived from Feather). See `licenses/lucide-LICENSE`.

## Analysis material

The repository documents observed protocol behavior and includes device
report captures used as test fixtures. Copies of vendor web bundles and
extracted source files are kept outside the tracked source tree.

Logitech HID++ 2.0 protocol definitions (`0x8100` onboard profile layout,
CRC-16-CCITT parameters, device quirks such as `INDEX_OFFSET`, battery
voltage-to-percent curve, and HID++ feature IDs) were cross-checked against
public documentation, [libratbag](https://github.com/libratbag/libratbag)
(MIT license), and [Solaar](https://github.com/pwr-Solaar/Solaar) (GPL-2.0
documentation reference). No third-party source code was copied into the
Rust implementation.

The GameSir G7 Pro register map and packet framing were cross-checked
against [questionablesyntax/g7ctl](https://github.com/questionablesyntax/g7ctl)
(Apache-2.0 protocol documentation), the Deadband G7 Pro protocol research in
[broroeror/gamesir-linux-tools](https://github.com/broroeror/gamesir-linux-tools)
(MIT), and decoded hardware captures. The Rust implementation uses those
wire-format facts and contains no third-party source code. Its test fixtures
are register dumps from a real GameSir G7 Pro running firmware 2.4.4 and
contain no personal data.
