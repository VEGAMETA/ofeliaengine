//! Game data can introduce new values without updating every translation.
use engine_loc::{Args, Localizer, compile, compile_translation, loc};

#[test]
fn portuguese_handles_unknown_and_missing_character_forms() -> Result<(), String> {
    let source = "ready = { $form ->\n    [formal] Ready to start\n   *[other] Ready\n}\n";
    let (en, errors) = compile("en", &[("base.ftl", source)]);
    assert!(errors.is_empty(), "{errors:?}");
    let pt = "ready = { $form ->\n    [masculine] Pronto\n    [feminine] Pronta\n   *[other] Tudo pronto\n}\n";
    let (br, errors) = compile_translation("pt-BR", &[("status.ftl", pt)], &en);
    assert!(errors.is_empty(), "{errors:?}");
    let mut l = Localizer::new(vec![en, br], "en").map_err(|e| e.to_string())?;
    l.set_locale(&["pt-BR"]);
    for (form, expected) in [
        ("feminine", "Pronta"),
        ("masculine", "Pronto"),
        ("nonbinary", "Tudo pronto"),
        ("custom", "Tudo pronto"),
        ("", "Tudo pronto"),
    ] {
        let args = Args::new().with("form", form);
        assert_eq!(l.text(loc!("ready"), &args), expected);
    }
    assert_eq!(l.text(loc!("ready"), &Args::new()), "Tudo pronto");
    Ok(())
}

#[test]
fn missing_default_reports_the_file_and_falls_back_to_source() -> Result<(), String> {
    let (en, _) = compile("en", &[("base.ftl", "ready = Ready\n")]);
    let broken = "ready = { $form ->\n    [masculine] Pronto\n    [feminine] Pronta\n}\n";
    let (br, errors) = compile_translation("pt-BR", &[("status.ftl", broken)], &en);
    assert!(
        errors
            .iter()
            .any(|d| d.error && d.to_string().contains("status.ftl"))
    );
    let mut l = Localizer::new(vec![en, br], "en").map_err(|e| e.to_string())?;
    l.set_locale(&["pt-BR"]);
    assert_eq!(l.text(loc!("ready"), &Args::new()), "Ready");
    Ok(())
}
