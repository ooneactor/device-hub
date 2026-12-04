//! 空調タブ: `Capabilities::climate` を持つデバイス (エアコン等) のセンサー表示と制御。
//!
//! Capabilities 駆動の原則に従い、デバイス名・ドライバ名での分岐は一切行わない。
//! - 上段: `ClimateCaps` で宣言された取得可能センサー (室内温度・室内湿度・外気温度・
//!   瞬時電力・積算電力量・異常状態) だけを表示する。未対応項目は自動で隠れる。
//! - 下段: `section::CLIMATE` の `SettingSpec` / `ActionSpec` を generic カードで描画する。

use crate::app::{Shell, Tab};
use crate::theme;
use crate::ui::{self, Btn};
use gpui_kit::prelude::*;
use gpui_kit::*;

impl Shell {
    pub fn page_climate(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(s) = self.cur() else {
            return div().into_any_element();
        };
        let (Some(caps), Some(state)) = (s.caps.clone(), s.state.clone()) else {
            return div().into_any_element();
        };
        let id = s.id.clone();

        let mut col = div().flex().flex_col().gap(px(theme::GAP));

        if let Some(cc) = &caps.climate {
            let cs = state.climate.clone().unwrap_or_default();
            let p = theme::pal();

            let mut metrics: Vec<AnyElement> = Vec::new();
            let metric_tile = |icon: &'static str,
                               label: &'static str,
                               value: String,
                               sub: Option<String>,
                               accent: Hsla| {
                div()
                    .flex_1()
                    .min_w(px(160.))
                    .p(px(14.))
                    .rounded(px(12.))
                    .bg(p.ctrl)
                    .border_1()
                    .border_color(p.hair)
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(ui::icon(icon, 14., accent))
                            .child(ui::faint(label)),
                    )
                    .child(
                        div()
                            .text_size(px(22.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.fg)
                            .child(value),
                    )
                    .when_some(sub, |d, t| d.child(ui::faint(t)))
                    .into_any_element()
            };

            if cc.indoor_temp {
                let val = cs
                    .indoor_temp_c
                    .map(|t| format!("{t} °C"))
                    .unwrap_or_else(|| "計測不能".into());
                metrics.push(metric_tile("thermometer", "室内温度", val, None, p.accent));
            }
            if cc.indoor_humidity {
                let val = cs
                    .indoor_humidity_pct
                    .map(|h| format!("{h} %"))
                    .unwrap_or_else(|| "計測不能".into());
                metrics.push(metric_tile("wind", "室内湿度", val, None, p.accent));
            }
            if cc.outdoor_temp {
                let (val, note) = match cs.outdoor_temp_c {
                    Some(t) => (format!("{t} °C"), None),
                    None => ("—".into(), Some("計測不能 (停止中など)".into())),
                };
                metrics.push(metric_tile(
                    "thermometer-snowflake",
                    "外気温度",
                    val,
                    note,
                    p.sub,
                ));
            }
            if cc.instant_power_w {
                let val = cs
                    .instant_power_w
                    .map(|w| format!("{w} W"))
                    .unwrap_or_else(|| "計測不能".into());
                metrics.push(metric_tile("zap", "瞬時消費電力", val, None, p.accent));
            }
            if cc.cumulative_energy_kwh {
                let val = cs
                    .cumulative_energy_kwh
                    .map(|kwh| format!("{kwh:.3} kWh"))
                    .unwrap_or_else(|| "計測不能".into());
                metrics.push(metric_tile("zap", "積算消費電力量", val, None, p.accent));
            }
            if cc.fault_status {
                let (val, note, color) = match cs.fault_detected {
                    Some(true) => (
                        "異常検出".into(),
                        cs.fault_code.map(|c| format!("コード 0x{c:04X}")),
                        p.warn,
                    ),
                    Some(false) => ("正常".into(), None, p.ok),
                    None => ("不明".into(), None, p.sub),
                };
                metrics.push(metric_tile("info", "機器状態", val, note, color));
            }

            if !metrics.is_empty() {
                let id_reload = id.clone();
                let refresh_btn = ui::button(
                    "climate-refresh",
                    "最新値を取得",
                    Some("refresh-cw"),
                    Btn::Glass,
                    cx,
                    move |this, _, cx| {
                        this.hub.reload(&id_reload);
                        this.toast("センサー・運転状態を読み直しています", false, cx);
                    },
                );
                let mut grid = div().flex().flex_wrap().gap(px(10.)).pt(px(4.)).pb(px(14.));
                for m in metrics {
                    grid = grid.child(m);
                }
                col = col.child(
                    ui::card_titled(
                        "センサー・運転状態",
                        "thermometer",
                        Some(refresh_btn.into_any_element()),
                    )
                    .child(ui::body().child(grid)),
                );
            }
        }

        let control_cards = self.section_cards(Tab::Climate, window, cx);
        if !control_cards.is_empty() {
            col = col.child(ui::grid2(control_cards));
        }

        col.into_any_element()
    }
}
