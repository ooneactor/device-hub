//! アプリ設定 (見た目・動作・バックエンド)。

use crate::app::{Modal, PopItem, Shell};
use crate::theme;
use crate::ui::{self, Btn};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::rc::Rc;
use std::sync::Arc;

impl Shell {
    pub fn page_settings(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = theme::pal();
        let light = theme::is_light();

        let mut accents = div().flex().gap(px(10.));
        for (i, (name, hx)) in theme::ACCENTS.iter().enumerate() {
            let on = theme::accent_index() as usize == i;
            accents = accents.child(
                div()
                    .id(SharedString::from(format!("accent-{i}")))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(4.))
                    .cursor_pointer()
                    .child(ui::swatch(theme::hex(*hx, 1.), 28., on))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(if on { p.fg } else { p.faint })
                            .child(*name),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        theme::set_accent(i as u8);
                        this.prefs.accent = i as u8;
                        this.prefs.save();
                        cx.notify();
                    })),
            );
        }

        let wall = self.prefs.wallpaper.clone();
        let look = ui::card_titled("見た目", "palette", None).child(
            ui::body()
                .pb(px(12.))
                .child(ui::row_first(
                    "デザイン",
                    None,
                    ui::segmented(
                        "theme-family",
                        &["Liquid Glass".into(), "Frost Graphite".into()],
                        theme::theme_family_index(),
                        cx,
                        |this, i, cx| this.set_theme_family(theme::THEME_FAMILIES[i].0, cx),
                    )
                    .w(px(270.)),
                ))
                .child(ui::row(
                    "テーマ",
                    None,
                    ui::segmented(
                        "theme",
                        &["ダーク".into(), "ライト".into()],
                        light as usize,
                        cx,
                        |this, i, cx| this.set_light(i == 1, cx),
                    )
                    .w(px(200.)),
                ))
                .when(!theme::is_graphite(), |d| {
                    d.child(ui::row("アクセントカラー", None, accents))
                })
                .child(ui::row(
                    "フォント",
                    Some("Geist / IBM Plex Sans JP / Zen Maru Gothic は同梱。他は未インストール時にフォールバック"),
                    ui::select(
                        "font",
                        theme::FONT_OPTIONS
                            .iter()
                            .enumerate()
                            .map(|(i, o)| PopItem::new(o.1, i == theme::font_index()))
                            .collect(),
                        theme::FONT_OPTIONS[theme::font_index()].1,
                        300.,
                        cx,
                        |this, i, _w, cx| {
                            let id = theme::FONT_OPTIONS[i].0;
                            theme::set_font_id(id);
                            // Zen Maru 系を初めて選んだときここで登録する。
                            theme::install_fonts(cx);
                            this.prefs.font = id.into();
                            this.prefs.save();
                            cx.notify();
                        },
                    ),
                ))
                .child(
                    div().px(px(14.)).pb(px(12.)).child(
                        div()
                            .font(theme::ui_font())
                            .text_size(px(14.))
                            .text_color(p.sub)
                            .child("プレビュー: あいうえお ABC 1600 DPI / 8KHz"),
                    ),
                )
                .child(ui::row(
                    "Liquid Glass",
                    Some("オフにすると不透明な面になり、GPU 負荷がさらに下がります"),
                    ui::toggle("glass", theme::glass_on(), cx, |this, on, cx| {
                        theme::set_glass(on);
                        this.prefs.glass = on;
                        this.prefs.save();
                        cx.notify();
                    }),
                ))
                .child(ui::row(
                    "アニメーション",
                    None,
                    ui::toggle("motion", theme::motion_on(), cx, |this, on, cx| {
                        theme::set_motion(on);
                        this.prefs.motion = on;
                        this.prefs.save();
                        cx.notify();
                    }),
                ))
                .child(ui::row(
                    "壁紙",
                    Some(match &wall {
                        Some(w) => w.as_str(),
                        None => {
                        if theme::is_graphite() {
                            "モノクロ (自動生成)"
                        } else {
                            "オーロラ (自動生成)"
                        }
                    }
                    }),
                    div()
                        .flex()
                        .gap(px(6.))
                        .child(ui::button(
                            "wall-pick",
                            "画像を選ぶ",
                            Some("image"),
                            Btn::Glass,
                            cx,
                            |_, _, cx| {
                                cx.spawn(async move |this: WeakEntity<Shell>, cx: &mut AsyncApp| {
                                    let Some(handle) = rfd::AsyncFileDialog::new()
                                        .add_filter("画像", &["png", "jpg", "jpeg"])
                                        .pick_file()
                                        .await
                                    else {
                                        return;
                                    };
                                    let path = handle.path().display().to_string();
                                    let _ = this.update(cx, |this, cx| {
                                        this.prefs.wallpaper = Some(path);
                                        this.prefs.save();
                                        cx.notify();
                                    });
                                })
                                .detach();
                            },
                        ))
                        .when(wall.is_some(), |d| {
                            d.child(ui::button(
                                "wall-reset",
                                "既定",
                                None,
                                Btn::Ghost,
                                cx,
                                |this, _, cx| {
                                    this.prefs.wallpaper = None;
                                    this.prefs.save();
                                    cx.notify();
                                },
                            ))
                        }),
                )),
        );

        let demo = self.hub.demo;
        let backend = ui::card_titled("デバイス接続", "usb", None).child(
            ui::body()
                .pb(px(12.))
                .child(ui::row_first(
                    "モード",
                    Some(if demo {
                        "デモデバイスを表示中 (実機には書き込みません)"
                    } else {
                        "接続された実機を使用中"
                    }),
                    ui::segmented(
                        "backend",
                        &["実機".into(), "デモ".into()],
                        demo as usize,
                        cx,
                        |this, i, cx| {
                            if i == 1 {
                                this.hub
                                    .switch_backend(Arc::new(devhub_core::demo::DemoHub::new()));
                            } else {
                                match devhub_hid::connect_with_eolia(this.prefs.eolia.to_hid_config())
                                {
                                    Ok((b, ctrl)) => {
                                        this.hub.switch_backend_with_eolia(b, Some(ctrl));
                                    }
                                    Err(e) => {
                                        this.toast(format!("HID を開けません: {e}"), true, cx)
                                    }
                                }
                            }
                            this.route = crate::app::Route::Settings;
                            cx.notify();
                        },
                    )
                    .w(px(200.)),
                ))
                .child(ui::row(
                    "再検索",
                    Some("2 秒ごとに自動で検索しています (エアコンは ECHONET マルチキャスト再探索)"),
                    ui::button(
                        "rescan2",
                        "今すぐ検索",
                        Some("refresh-cw"),
                        Btn::Glass,
                        cx,
                        |this, _, cx| {
                            this.hub.trigger_eolia_refresh();
                            this.hub.scan();
                            cx.notify();
                        },
                    ),
                )),
        );

        let eolia_timeouts = [1000u32, 1500, 2500, 4000];
        let cur_timeout_idx = eolia_timeouts
            .iter()
            .enumerate()
            .min_by_key(|(_, &ms)| ms.abs_diff(self.prefs.eolia.discovery_timeout_ms))
            .map(|(i, _)| i)
            .unwrap_or(1);
        let timeout_help = format!(
            "マルチキャスト応答の待機時間 (現在: {} ms)",
            self.prefs.eolia.discovery_timeout_ms
        );
        let fallback_desc = if self.prefs.eolia.fallback_ips.is_empty() {
            "未指定 (224.0.23.0:3610 マルチキャスト自動探索のみ)".to_string()
        } else {
            self.prefs.eolia.fallback_ips.join(", ")
        };
        let cur_fallback_str = self.prefs.eolia.fallback_ips.join(", ");
        let eolia_err = self.hub.eolia_error();
        let mut eolia_body = ui::body()
            .pb(px(12.))
            .child(ui::row_first(
                "LAN 自動探索を有効にする",
                Some("224.0.23.0:3610 のマルチキャストでエオリアを自動検出します (IP 固定不要・既定 OFF)"),
                ui::toggle(
                    "eolia-enabled",
                    self.prefs.eolia.enabled,
                    cx,
                    |this, on, cx| {
                        this.prefs.eolia.enabled = on;
                        this.prefs.save();
                        this.hub.update_eolia_config(this.prefs.eolia.to_hid_config());
                        this.hub.scan();
                        cx.notify();
                    },
                ),
            ))
            .child(ui::row(
                "探索タイムアウト",
                Some(&timeout_help),
                ui::segmented(
                    "eolia-timeout",
                    &["1.0秒".into(), "1.5秒".into(), "2.5秒".into(), "4.0秒".into()],
                    cur_timeout_idx,
                    cx,
                    move |this, i, cx| {
                        this.prefs.eolia.discovery_timeout_ms = eolia_timeouts[i];
                        this.prefs.save();
                        this.hub.update_eolia_config(this.prefs.eolia.to_hid_config());
                        cx.notify();
                    },
                )
                .w(px(260.)),
            ))
            .child(ui::row(
                "フォールバック IP (任意)",
                Some(&fallback_desc),
                ui::button(
                    "eolia-fallback-edit",
                    "編集",
                    Some("pencil"),
                    Btn::Glass,
                    cx,
                    move |this, w, cx| {
                        this.modal = Some(Modal::Text {
                            title: "フォールバック IP (カンマ区切り・空でマルチキャストのみ)".into(),
                            on_ok: Rc::new(|this, v, _, cx| {
                                let mut ips: Vec<String> = Vec::new();
                                for raw in v
                                    .split([',', '、', ' ', '\t', '\u{3000}'])
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    if raw.parse::<std::net::Ipv4Addr>().is_err() {
                                        this.toast(
                                            format!("IPv4 形式が不正です: {raw}"),
                                            true,
                                            cx,
                                        );
                                        return;
                                    }
                                    if !ips.iter().any(|existing| existing == raw) {
                                        ips.push(raw.to_string());
                                    }
                                }
                                this.prefs.eolia.fallback_ips = ips;
                                this.prefs.save();
                                this.hub.update_eolia_config(this.prefs.eolia.to_hid_config());
                                this.hub.scan();
                                cx.notify();
                            }),
                        });
                        this.input("modal", "", "例: 192.168.11.6 (通常は空で可)", w, cx);
                        this.set_input("modal", &cur_fallback_str, w, cx);
                        cx.notify();
                    },
                ),
            ))
            .child(ui::row(
                "エアコンを再探索",
                Some("識別番号 (0x83) で個体を識別し、再探索で最新の IP へ再接続します"),
                ui::button(
                    "eolia-rescan",
                    "今すぐ探索",
                    Some("refresh-cw"),
                    Btn::Glass,
                    cx,
                    |this, _, cx| {
                        this.hub.trigger_eolia_refresh();
                        this.hub.scan();
                        this.toast("LAN 上のエアコンを再探索しています", false, cx);
                    },
                ),
            ));
        if let Some(err) = eolia_err {
            eolia_body = eolia_body.child(
                div()
                    .px(px(14.))
                    .pb(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(ui::chip("エラー", p.warn))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.))
                            .text_color(p.warn)
                            .child(err),
                    ),
            );
        }
        let eolia_card = ui::card_titled("ECHONET Lite (エアコン)", "wifi", None).child(eolia_body);

        let fw = ui::card_titled("ファームウェア更新", "download", None).child(
            ui::body()
                .pb(px(12.))
                .child(ui::row_first(
                    "更新を確認する",
                    Some(
                        "起動時に公式の配布元を確認します (24 時間に 1 回まで・書き込みはしません)",
                    ),
                    ui::toggle("fw-check", self.prefs.fw_check, cx, |this, on, cx| {
                        this.prefs.fw_check = on;
                        this.prefs.save();
                        this.hub.fw_enabled = on;
                        cx.notify();
                    }),
                ))
                .child(ui::row(
                    "Windows 通知にも出す",
                    Some("新しいファームウェアが見つかったら通知センターにも表示"),
                    ui::toggle(
                        "fw-native",
                        self.prefs.fw_native_notify,
                        cx,
                        |this, on, cx| {
                            this.prefs.fw_native_notify = on;
                            this.prefs.save();
                            this.hub.fw_native = on;
                            cx.notify();
                        },
                    ),
                ))
                .child(ui::row(
                    "今すぐ確認",
                    Some("接続中のデバイス全部を確認します"),
                    ui::button(
                        "fw-now",
                        "確認",
                        Some("refresh-cw"),
                        Btn::Glass,
                        cx,
                        |this, _, cx| {
                            let n = this.hub.check_all_firmware(true);
                            let msg = if n == 0 {
                                "確認できるデバイスがありません (対応デバイスを開いてください)"
                                    .to_string()
                            } else {
                                format!("{n} 台のファームウェアを確認しています…")
                            };
                            this.toast(msg, false, cx);
                        },
                    ),
                )),
        );

        let resident_card = ui::card_titled("常駐・起動", "power", None).child(
            ui::body()
                .pb(px(12.))
                .child(ui::row_first(
                    "閉じたらトレイに常駐",
                    Some("× で窓を隠し、自動プロファイルと電池監視を続けます。HID を掴んだままになるため Web 版やベンダーアプリと同時には使わないでください"),
                    ui::toggle(
                        "close-to-tray",
                        self.prefs.close_to_tray,
                        cx,
                        |this, on, cx| {
                            this.prefs.close_to_tray = on;
                            this.prefs.save();
                            crate::resident::set_close_to_tray(on);
                            cx.notify();
                        },
                    ),
                ))
                .child(ui::row(
                    "Windows 起動時に開始 (最小化)",
                    Some("HKCU の Run キーに登録します。OFF にすると同じ値を削除して元に戻ります"),
                    ui::toggle(
                        "autostart",
                        crate::resident::autostart_enabled(),
                        cx,
                        |this, on, cx| {
                            if let Err(e) = crate::resident::set_autostart(on) {
                                this.toast(e, true, cx);
                            }
                            cx.notify();
                        },
                    ),
                ))
                .child(ui::row(
                    "トレイアイコン",
                    Some("クリックで開く / 右クリックで終了。接続中デバイスの電池残量をツールチップに表示します"),
                    ui::faint(if crate::resident::tray_active() { "常駐中" } else { "利用できません" }),
                )),
        );

        let upd = self.app_update.clone();
        let upd_busy = self.app_update_busy;
        let mut upd_body = ui::body()
            .pb(px(12.))
            .child(ui::row_first(
                "自動で確認",
                Some("1 日 1 回まで GitHub Releases を確認します。ダウンロードやインストールはしません"),
                ui::toggle(
                    "app-update-auto",
                    self.prefs.app_update_check,
                    cx,
                    |this, on, cx| {
                        this.prefs.app_update_check = on;
                        this.prefs.save();
                        cx.notify();
                    },
                ),
            ))
            .child(ui::row(
                "今すぐ確認",
                Some(if upd_busy { "確認しています…" } else { "GitHub の最新リリースと比較します" }),
                ui::button(
                    "app-update-now",
                    if upd_busy { "確認中…" } else { "確認" },
                    Some("refresh-cw"),
                    Btn::Glass,
                    cx,
                    |this, _, cx| this.check_app_update(true, cx),
                ),
            ));
        if let Some(u) = upd {
            let url = u.url.clone();
            let status = if u.newer {
                format!("新しい v{} があります (現在 v{})", u.latest, env!("CARGO_PKG_VERSION"))
            } else {
                format!("最新版です (v{})", env!("CARGO_PKG_VERSION"))
            };
            upd_body = upd_body.child(
                div()
                    .px(px(14.))
                    .pb(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(if u.newer { ui::chip("更新あり", p.warn) } else { ui::chip("最新", p.ok) })
                    .child(div().flex_1().text_size(px(12.5)).text_color(p.sub).child(status))
                    .child(ui::button(
                        "app-update-open",
                        "リリースページ",
                        Some("external-link"),
                        if u.newer { Btn::Primary } else { Btn::Glass },
                        cx,
                        move |_, _, cx| cx.open_url(&url),
                    )),
            );
        }
        let app_update = ui::card_titled("アプリの更新", "download", None).child(upd_body);

        let about = ui::card_titled("このアプリについて", "info", None).child(
            ui::body()
                .pb(px(14.))
                .gap(px(6.))
                .pt(px(4.))
                .child(ui::sub(format!("Device Hub {}", env!("CARGO_PKG_VERSION"))))
                .child(ui::faint("mouse.fit / hub.xsyd.top の設定をブラウザなしで行うための個人用ツール。GPUI + Liquid Glass。"))
                .child(ui::faint("新しいデバイスの追加方法: docs/ADD_DEVICE.md")),
        );

        div()
            .id("settings-scroll")
            .size_full()
            .overflow_y_scroll().smooth_wheel()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(theme::PAGE_GAP))
                    .p(px(theme::PAGE_PAD))
                    .pt(px(theme::PAGE_TOP))
                    .pb(px(theme::PAGE_BOT))
                    .child(ui::title("アプリ設定"))
                    .child(ui::grid2(vec![
                        look.into_any_element(),
                        backend.into_any_element(),
                        eolia_card.into_any_element(),
                        fw.into_any_element(),
                        resident_card.into_any_element(),
                        app_update.into_any_element(),
                        about.into_any_element(),
                    ])),
            )
    }
}
