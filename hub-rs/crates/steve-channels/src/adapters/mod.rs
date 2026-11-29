pub mod ext_ws;
pub mod feishu;

#[cfg(test)]
mod tests {
    use steve_modules::accounts::connections::{ConnectionProvider, fields_shown};

    fn chinese(s: &str) -> bool {
        s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
    }

    /// Every text an adapter shows on the 接入 page and in its form, in one language.
    fn texts(p: &dyn ConnectionProvider) -> Vec<String> {
        let i = p.integration();
        let mut out = vec![p.display_name(), i.provider_name];
        for c in i.capabilities {
            out.extend(c.note);
            out.extend(c.scopes.into_iter().map(|s| s.purpose));
        }
        for f in fields_shown(p).unwrap_or_default() {
            out.push(f.label);
            out.extend(f.hint);
        }
        out
    }

    fn adapters() -> Vec<Box<dyn ConnectionProvider>> {
        vec![
            Box::new(super::feishu::auth::FeishuApp::new()),
            Box::new(super::feishu::auth::FeishuUser::new(
                super::feishu::client::Domain::Feishu,
            )),
            Box::new(super::ext_ws::ExtWs::new()),
        ]
    }

    #[test]
    fn adapter_text_is_in_english_for_english_readers() {
        for p in adapters() {
            for t in steve_i18n::with(steve_i18n::EN, || texts(p.as_ref())) {
                assert!(!chinese(&t), "{}: {t}", p.id());
            }
        }
        let en = steve_i18n::with(steve_i18n::EN, || texts(adapters()[0].as_ref()));
        assert!(en.contains(&"Feishu / Lark".to_string()), "{en:?}");
        assert!(en.contains(&"Feishu app bot".to_string()), "{en:?}");
    }

    #[test]
    fn adapter_text_stays_as_declared_in_chinese() {
        for p in adapters() {
            let zh = steve_i18n::with(steve_i18n::ZH_CN, || texts(p.as_ref()));
            let i = p.integration();
            assert_eq!(zh[0], p.name());
            assert_eq!(zh[1], i.provider_name);
        }
        let zh = steve_i18n::with(steve_i18n::ZH_CN, || texts(adapters()[0].as_ref()));
        assert!(zh.contains(&"飞书 / Lark".to_string()), "{zh:?}");
        assert!(zh.contains(&"收群里 @机器人 的消息".to_string()), "{zh:?}");
    }
}
