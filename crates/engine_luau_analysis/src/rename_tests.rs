use super::*;
use std::sync::atomic::AtomicBool;

fn folder(name: &str) -> std::path::PathBuf {
    let dir =
        std::env::temp_dir().join(format!("ofelia-luau-rename-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn apply_plan_to_disk_and_analysis(dir: &std::path::Path, a: &mut Analysis, plan: &RenamePlan) {
    for f in &plan.files {
        let path = dir.join(&f.module);
        let raw = if f.from_open_buffer {
            a.index.read_raw_text(&f.module).unwrap().0
        } else {
            std::fs::read_to_string(&path).unwrap()
        };
        assert_eq!(
            engine_core::hash::state_hash64(raw.as_bytes()),
            f.base_hash,
            "base_hash mismatch for {}",
            f.module
        );
        let updated = apply_text_edits(&raw, &f.edits).unwrap();
        if f.from_open_buffer {
            a.set_source(&f.module, &updated);
        } else {
            std::fs::write(&path, &updated).unwrap();
            a.notify_disk_change(&f.module);
        }
    }
}

#[test]
fn rename_valid_local_param_loop_closure_and_unshadowing() {
    let dir = folder("valid-locals");
    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    let src = "\
--!strict
local count = 1
local function add(step: number): number
    local total = count + step
    for i = 1, 3 do
        total += i
    end
    return total
end
local function sibling(): number
    local other = 10
    return other
end
do
    local count = 99
    local _ = count
end
return add(count) + sibling()
";
    a.set_source("scripts/locals.luau", src);

    // 1. Rename outer `count` -> `base_count` (unshadowing inner `count` cleanly!).
    let prep = a.prepare_rename("scripts/locals.luau", 1, 6).unwrap();
    assert_eq!(prep.symbol, "count");
    assert_eq!(prep.kind, SymbolKind::Local);
    assert_eq!(prep.span, ((1, 6), (1, 11)));

    let plan = a
        .plan_rename("scripts/locals.luau", 1, 6, "base_count", None)
        .unwrap();
    assert!(!plan.is_cross_file);
    assert_eq!(plan.files.len(), 1);
    assert_eq!(plan.files[0].edits.len(), 3, "{plan:#?}");
    let edited = apply_text_edits(src, &plan.files[0].edits).unwrap();
    assert!(edited.contains("local base_count = 1"));
    assert!(edited.contains("local total = base_count + step"));
    assert!(edited.contains("return add(base_count) + sibling()"));
    // Inner shadowed `count` must remain untouched!
    assert!(edited.contains("local count = 99"));
    assert!(edited.contains("local _ = count"));

    // 2. Rename inner shadowed `count` -> `inner_count` (clean unshadowing!).
    let plan_inner = a
        .plan_rename("scripts/locals.luau", 14, 10, "inner_count", None)
        .unwrap();
    assert_eq!(plan_inner.files[0].edits.len(), 2);
    let edited_inner = apply_text_edits(src, &plan_inner.files[0].edits).unwrap();
    assert!(edited_inner.contains("local count = 1"));
    assert!(edited_inner.contains("local inner_count = 99"));
    assert!(edited_inner.contains("local _ = inner_count"));

    // 3. Rename `total` inside `add` to `other` (exists only in sibling function -> allowed!).
    let plan_sib = a
        .plan_rename("scripts/locals.luau", 3, 10, "other", None)
        .unwrap();
    assert_eq!(plan_sib.files[0].edits.len(), 3);

    // 4. Rename parameter `step` -> `delta` and loop variable `i` -> `idx`.
    let plan_param = a
        .plan_rename("scripts/locals.luau", 2, 19, "delta", None)
        .unwrap();
    assert_eq!(plan_param.files[0].edits.len(), 2);
    let plan_loop = a
        .plan_rename("scripts/locals.luau", 4, 8, "idx", None)
        .unwrap();
    assert_eq!(plan_loop.files[0].edits.len(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_valid_module_isolated_global() {
    let dir = folder("valid-global");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("scripts/a.luau"),
        "SCORE = 0\nlocal function bump()\n    SCORE = SCORE + 1\nend\nbump()\nreturn SCORE\n",
    )
    .unwrap();
    std::fs::write(dir.join("scripts/b.luau"), "SCORE = 100\nreturn SCORE\n").unwrap();

    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    let plan = a
        .plan_rename("scripts/a.luau", 0, 0, "POINTS", None)
        .unwrap();
    assert_eq!(plan.kind, SymbolKind::Global);
    assert!(!plan.is_cross_file);
    assert_eq!(plan.files.len(), 1);
    assert_eq!(plan.files[0].module, "scripts/a.luau");
    assert_eq!(plan.files[0].edits.len(), 4);

    apply_plan_to_disk_and_analysis(&dir, &mut a, &plan);
    assert!(
        std::fs::read_to_string(dir.join("scripts/a.luau"))
            .unwrap()
            .contains("POINTS = POINTS + 1")
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("scripts/b.luau")).unwrap(),
        "SCORE = 100\nreturn SCORE\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_valid_cross_file_property_reexport_and_oop() {
    let dir = folder("valid-cross-file");
    std::fs::create_dir_all(dir.join("scripts/shared")).unwrap();
    std::fs::write(
        dir.join(".luaurc"),
        r#"{"aliases":{"Shared":"scripts/shared"}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/shared/math.luau"),
        "--!strict\nlocal Math = {}\nfunction Math.double(n: number): number\n    return n * 2\nend\nreturn Math\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/mid.luau"),
        "--!strict\nlocal Math = require(\"@shared/math\")\nreturn { double = Math.double }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/app.luau"),
        "--!strict\nlocal Math = require(\"@shared/math\")\nlocal Mid = require(\"./mid\")\nreturn Math.double(2) + Mid.double(3)\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/other.luau"),
        "--!strict\nlocal Other = { double = function(x: number): number return x end }\nreturn Other.double(1)\n",
    )
    .unwrap();

    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    let plan = a
        .plan_rename("scripts/shared/math.luau", 2, 14, "times_two", None)
        .unwrap();
    assert_eq!(plan.kind, SymbolKind::Property);
    assert!(plan.is_cross_file);
    let mods: Vec<&str> = plan.files.iter().map(|f| f.module.as_str()).collect();
    assert_eq!(
        mods,
        vec![
            "scripts/app.luau",
            "scripts/mid.luau",
            "scripts/shared/math.luau"
        ],
        "{plan:#?}"
    );

    apply_plan_to_disk_and_analysis(&dir, &mut a, &plan);
    for m in [
        "scripts/shared/math.luau",
        "scripts/mid.luau",
        "scripts/app.luau",
        "scripts/other.luau",
    ] {
        let diags = a.check(m);
        assert!(
            diags.is_empty(),
            "post-rename diagnostics in {m}: {diags:?}"
        );
    }
    assert!(
        std::fs::read_to_string(dir.join("scripts/other.luau"))
            .unwrap()
            .contains("Other.double(1)"),
        "unrelated table property must stay untouched"
    );

    // OOP metatable method & field rename across files (idiomatic `return setmetatable({ count = 0 }, Counter)`
    // without explicit `:: CounterData` cast!).
    std::fs::write(
        dir.join("scripts/counter.luau"),
        "--!strict\nlocal Counter = {}\nCounter.__index = Counter\nexport type Counter = typeof(setmetatable({ count = 0 }, Counter))\nfunction Counter.new(): Counter\n    return setmetatable({ count = 0 }, Counter)\nend\nfunction Counter.inc(self: Counter, n: number)\n    self.count += n\nend\nreturn Counter\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/use_counter.luau"),
        "--!strict\nlocal Counter = require(\"./counter\")\nlocal c = Counter.new()\nc:inc(4)\nreturn c.count\n",
    )
    .unwrap();
    a.notify_disk_change("scripts/counter.luau");
    a.notify_disk_change("scripts/use_counter.luau");
    assert_eq!(a.check("scripts/counter.luau"), []);
    assert_eq!(a.check("scripts/use_counter.luau"), []);

    let inc_plan = a
        .plan_rename("scripts/counter.luau", 7, 17, "bump", None)
        .unwrap();
    assert!(inc_plan.is_cross_file);
    apply_plan_to_disk_and_analysis(&dir, &mut a, &inc_plan);
    assert_eq!(a.check("scripts/counter.luau"), []);
    assert_eq!(a.check("scripts/use_counter.luau"), []);

    let count_plan = a
        .plan_rename("scripts/use_counter.luau", 4, 9, "total", None)
        .unwrap();
    assert!(count_plan.is_cross_file);
    apply_plan_to_disk_and_analysis(&dir, &mut a, &count_plan);
    assert_eq!(a.check("scripts/counter.luau"), []);
    assert_eq!(a.check("scripts/use_counter.luau"), []);

    // Symmetric rename starting from inside `return setmetatable({ total = 0 }, Counter)`.
    let count_back = a
        .plan_rename("scripts/counter.luau", 5, 27, "value", None)
        .unwrap();
    assert!(count_back.is_cross_file);
    apply_plan_to_disk_and_analysis(&dir, &mut a, &count_back);
    assert_eq!(a.check("scripts/counter.luau"), []);
    assert_eq!(a.check("scripts/use_counter.luau"), []);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_valid_types_private_exported_composite_and_prefix() {
    let dir = folder("valid-types");
    std::fs::create_dir_all(dir.join("scripts/shared")).unwrap();
    std::fs::write(
        dir.join("scripts/shared/types.luau"),
        "\
--!strict
export type Point = { x: number, y: number }
type Secret = number
local function wrap(s: Secret?): Secret | nil
    return s
end
local p: Point = { x = 1, y = 2 }
return { origin = p, wrap = wrap }
",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/consumer.luau"),
        "\
--!strict
local Types = require(\"./shared/types\")
local function read_x(p: Types.Point?): number
    if p then
        return p.x
    end
    return 0
end
local function inner(): string
    type Point = string
    local q: Point = \"hi\"
    return q
end
local p: Types.Point = { x = 10, y = 20 }
return read_x(p) + #inner()
",
    )
    .unwrap();

    let mut a = Analysis::new(&dir, Solver::Old).unwrap();

    // 1. Private `type Secret` used inside optional (`Secret?`) and union (`Secret | nil`).
    let secret_plan = a
        .plan_rename("scripts/shared/types.luau", 2, 5, "Hidden", None)
        .unwrap();
    assert!(!secret_plan.is_cross_file);
    assert_eq!(secret_plan.files[0].edits.len(), 3, "{secret_plan:#?}");
    apply_plan_to_disk_and_analysis(&dir, &mut a, &secret_plan);
    assert!(a.check("scripts/shared/types.luau").is_empty());

    // 2. Exported `export type Point` -> `Vec2` across files (including `Types.Point?`),
    //    leaving shadowed `type Point = string` inside `inner()` untouched.
    let point_plan = a
        .plan_rename("scripts/shared/types.luau", 1, 12, "Vec2", None)
        .unwrap();
    assert!(point_plan.is_cross_file);
    apply_plan_to_disk_and_analysis(&dir, &mut a, &point_plan);
    let consumer_after = std::fs::read_to_string(dir.join("scripts/consumer.luau")).unwrap();
    assert!(consumer_after.contains("p: Types.Vec2?"));
    assert!(consumer_after.contains("local p: Types.Vec2 ="));
    assert!(consumer_after.contains("type Point = string"));
    assert!(consumer_after.contains("local q: Point = \"hi\""));
    assert!(a.check("scripts/consumer.luau").is_empty());

    // 3. Local module prefix `Types` in `Types.Vec2`.
    let pref_plan = a
        .plan_rename("scripts/consumer.luau", 2, 26, "TMod", None)
        .unwrap();
    assert_eq!(pref_plan.kind, SymbolKind::Local);
    assert!(!pref_plan.is_cross_file);
    assert_eq!(pref_plan.files[0].edits.len(), 3, "{pref_plan:#?}");
    apply_plan_to_disk_and_analysis(&dir, &mut a, &pref_plan);
    assert!(a.check("scripts/consumer.luau").is_empty());

    // 4. Property `x` on `export type Vec2 = { x: number, y: number }`.
    let prop_plan = a
        .plan_rename("scripts/shared/types.luau", 1, 21, "px", None)
        .unwrap();
    assert!(prop_plan.is_cross_file);
    apply_plan_to_disk_and_analysis(&dir, &mut a, &prop_plan);
    assert!(a.check("scripts/shared/types.luau").is_empty());
    assert!(a.check("scripts/consumer.luau").is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_blocks_invalid_identifiers_keywords_unchanged_and_no_symbol() {
    let dir = folder("blocks-ident");
    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    a.set_source(
        "scripts/a.luau",
        "--!strict\n-- comment here\nlocal value = 42\nreturn value\n",
    );

    // Comment & numeric literal -> NoSymbol.
    assert_eq!(
        a.prepare_rename("scripts/a.luau", 1, 5),
        Err(RenameBlocked::NoSymbol)
    );
    assert_eq!(
        a.prepare_rename("scripts/a.luau", 2, 14),
        Err(RenameBlocked::NoSymbol)
    );

    // Unchanged name.
    assert_eq!(
        a.plan_rename("scripts/a.luau", 2, 6, "value", None),
        Err(RenameBlocked::UnchangedName)
    );

    // Invalid identifiers & all reserved Luau keywords.
    for bad in [
        "",
        "1abc",
        "a-b",
        "a b",
        "foo.bar",
        "привет",
        "and",
        "break",
        "do",
        "else",
        "elseif",
        "end",
        "false",
        "for",
        "function",
        "if",
        "in",
        "local",
        "nil",
        "not",
        "or",
        "repeat",
        "return",
        "then",
        "true",
        "until",
        "while",
    ] {
        assert!(
            matches!(
                a.plan_rename("scripts/a.luau", 2, 6, bad, None),
                Err(RenameBlocked::InvalidIdentifier { .. })
            ),
            "expected InvalidIdentifier for {bad:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_blocks_builtins_engine_api_implicit_self_and_ambiguous() {
    let dir = folder("blocks-builtins");
    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    a.add_definitions(
        "@ofelia",
        "\
declare extern type Transform with
    translation: vector
end
declare extern type Entity with
    Transform: Transform
    name: string?
end
declare world: {
    find: (name: string) -> Entity?,
}
",
    )
    .unwrap();
    a.set_source(
        "scripts/u.luau",
        "\
--!strict
type A = { id: number }
type B = { id: number }
local T = { n = 1 }
function T:inc(): number
    return self.n
end
local function test(e: Entity, u: A | B, dyn: any): number
    print(math.sin(1))
    local _ = world.find(\"hero\")
    local _p = e.Transform.translation
    local _d = u[\"id\"]
    return u.id + dyn.foo + T:inc()
end
return test
",
    );

    // Built-in global `print`, stdlib `math.sin`, engine `world.find`, `Entity`, `e.Transform`,
    // `e.Transform.translation`.
    assert!(matches!(
        a.prepare_rename("scripts/u.luau", 8, 5),
        Err(RenameBlocked::BuiltinOrEngine { .. })
    ));
    assert!(matches!(
        a.prepare_rename("scripts/u.luau", 8, 16),
        Err(RenameBlocked::BuiltinOrEngine { .. })
    ));
    assert!(matches!(
        a.prepare_rename("scripts/u.luau", 9, 21),
        Err(RenameBlocked::BuiltinOrEngine { .. })
    ));
    assert!(matches!(
        a.prepare_rename("scripts/u.luau", 7, 25),
        Err(RenameBlocked::BuiltinOrEngine { .. })
    ));
    assert!(matches!(
        a.prepare_rename("scripts/u.luau", 10, 18),
        Err(RenameBlocked::BuiltinOrEngine { .. })
    ));
    assert!(matches!(
        a.prepare_rename("scripts/u.luau", 10, 29),
        Err(RenameBlocked::BuiltinOrEngine { .. })
    ));

    // Implicit `self` in `function T:inc() return self.n end`.
    assert!(matches!(
        a.prepare_rename("scripts/u.luau", 5, 12),
        Err(RenameBlocked::BuiltinOrEngine { .. })
    ));

    // Ambiguous union `u.id`, `any`-typed `dyn.foo`, and dynamic string index `u["id"]`.
    assert!(matches!(
        a.prepare_rename("scripts/u.luau", 12, 13),
        Err(RenameBlocked::AmbiguousSymbol { .. })
    ));
    assert!(matches!(
        a.prepare_rename("scripts/u.luau", 12, 23),
        Err(RenameBlocked::AmbiguousSymbol { .. })
    ));
    assert!(matches!(
        a.prepare_rename("scripts/u.luau", 11, 18),
        Err(RenameBlocked::AmbiguousSymbol { .. })
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_blocks_components_serialized_props_and_hooks_allows_custom_hooks() {
    let dir = folder("blocks-components");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("scripts/door.luau"),
        "\
--!strict
local Door = component(\"Door\", {
    speed = 2.0,
})
type Self = Script<typeof(Door.props)>
function Door.on_tick(self, dt: number)
    self.speed = self.speed + dt + Door.props.speed
end
function Door.open(self: Self)
    self.speed = self.speed + 1
end
system(\"Sim\", {
    on_tick = function(_dt: number) end,
})
return Door
",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/lever.luau"),
        "\
--!strict
local function pull(e: Entity)
    e.Door.speed = 5.0
    e:send(\"open\")
end
return { pull = pull, on_reload = function() end }
",
    )
    .unwrap();

    let defs = "\
declare extern type ScriptSelf with
    function after(self, seconds: number, hook: string): ()
    function send(self, event: string): ()
end
declare extern type Door with
    speed: number
end
declare extern type Entity with
    Door: Door
    function send(self, event: string): ()
end
export type Script<P> = P & ScriptSelf
type ScriptComponent<P> = {
    name: string,
    props: P,
    on_tick: ((self: P & ScriptSelf, dt: number) -> ())?,
    [string]: any,
}
declare function component<P>(name: string, props: P): ScriptComponent<P>
declare function system(name: string, hooks: { on_tick: ((dt: number) -> ())? }): ()
";
    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    a.add_definitions("@ofelia", defs).unwrap();

    // Component name `"Door"` and `e.Door`.
    assert!(matches!(
        a.prepare_rename("scripts/door.luau", 1, 25),
        Err(RenameBlocked::ComponentName { ref component }) if component == "Door"
    ));
    assert!(matches!(
        a.prepare_rename("scripts/lever.luau", 2, 7),
        Err(RenameBlocked::ComponentName { ref component }) if component == "Door"
    ));

    // Serialized component prop `speed` from ALL 4 sites: `{ speed = 2.0 }`, `self.speed`,
    // `Door.props.speed`, and cross-file `e.Door.speed`!
    for (m, l, c) in [
        ("scripts/door.luau", 2, 5),
        ("scripts/door.luau", 6, 10),
        ("scripts/door.luau", 6, 47),
        ("scripts/lever.luau", 2, 12),
    ] {
        assert!(
            matches!(
                a.prepare_rename(m, l, c),
                Err(RenameBlocked::SerializedComponentProp { ref component, ref prop })
                    if component == "Door" && prop == "speed"
            ),
            "expected SerializedComponentProp at {m}:{l}:{c}, got {:?}",
            a.prepare_rename(m, l, c)
        );
    }

    // Registered engine hooks & reserved fields: `Door.on_tick`, `Door.props`, `system.on_tick`,
    // module export `on_reload`.
    assert!(matches!(
        a.prepare_rename("scripts/door.luau", 5, 15),
        Err(RenameBlocked::EngineHook { ref hook, .. }) if hook == "on_tick"
    ));
    assert!(matches!(
        a.prepare_rename("scripts/door.luau", 4, 32),
        Err(RenameBlocked::EngineHook { ref hook, .. }) if hook == "props"
    ));
    assert!(matches!(
        a.prepare_rename("scripts/door.luau", 12, 5),
        Err(RenameBlocked::EngineHook { ref hook, .. }) if hook == "on_tick"
    ));
    assert!(matches!(
        a.prepare_rename("scripts/lever.luau", 5, 24),
        Err(RenameBlocked::EngineHook { ref hook, .. }) if hook == "on_reload"
    ));

    // Custom hook `Door.open`: renaming to `unlock` IS allowed and surfaces `e:send("open")` in
    // `potential_dynamic` without editing the string literal; renaming to `on_tick` IS blocked!
    assert!(matches!(
        a.plan_rename("scripts/door.luau", 8, 15, "on_tick", None),
        Err(RenameBlocked::ShadowingOrCaptureConflict { .. })
    ));
    let open_plan = a
        .plan_rename("scripts/door.luau", 8, 15, "unlock", None)
        .unwrap();
    assert_eq!(open_plan.files.len(), 1);
    assert_eq!(open_plan.files[0].module, "scripts/door.luau");
    assert!(
        open_plan
            .potential_dynamic
            .iter()
            .any(|r| r.module == "scripts/lever.luau" && r.start.0 == 3),
        "e:send(\"open\") must appear in potential_dynamic: {open_plan:#?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_blocks_readonly_generated_and_syntax_errors_only_in_affected() {
    let dir = folder("blocks-ro-syntax");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::create_dir_all(dir.join("types")).unwrap();

    std::fs::write(
        dir.join("scripts/lib.luau"),
        "--!strict\nlocal Lib = {}\nfunction Lib.ping(): number return 1 end\nreturn Lib\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/user.luau"),
        "--!strict\nlocal Lib = require(\"./lib\")\nreturn Lib.ping()\n",
    )
    .unwrap();
    // Unrelated broken script MUST NOT block rename of `Lib.ping`.
    std::fs::write(dir.join("scripts/unrelated_broken.luau"), "local x = = =\n").unwrap();

    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    let ok_plan = a
        .plan_rename("scripts/lib.luau", 2, 13, "pong", None)
        .unwrap();
    assert!(ok_plan.is_cross_file);

    // 1. Generated `.d.luau` file blocked.
    a.set_source("types/ofelia.d.luau", "local x = 1\nreturn x\n");
    assert!(matches!(
        a.prepare_rename("types/ofelia.d.luau", 0, 6),
        Err(RenameBlocked::ReadOnlyOrGenerated { .. })
    ));

    // 2. Caller-marked read-only module in `RenameOptions` blocked.
    let mut opts = RenameOptions::default();
    opts.read_only_modules
        .insert(String::from("scripts/user.luau"));
    assert!(matches!(
        a.plan_rename_with_options("scripts/lib.luau", 2, 13, "pong", &opts, None),
        Err(RenameBlocked::ReadOnlyOrGenerated { ref module, .. }) if module == "scripts/user.luau"
    ));

    // 3. Disk read-only attribute on affected dependent file blocks rename.
    let user_path = dir.join("scripts/user.luau");
    let mut perms = std::fs::metadata(&user_path).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&user_path, perms).unwrap();
    let ro_res = a.plan_rename("scripts/lib.luau", 2, 13, "pong", None);
    // Restore writable before assertions so cleanup always succeeds (Windows 11-only engine).
    let mut perms_rw = std::fs::metadata(&user_path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms_rw.set_readonly(false);
    std::fs::set_permissions(&user_path, perms_rw).unwrap();
    assert!(
        matches!(
            ro_res,
            Err(RenameBlocked::ReadOnlyOrGenerated { ref module, .. }) if module == "scripts/user.luau"
        ),
        "{ro_res:?}"
    );

    // 4. Syntax error in an affected file blocks rename.
    a.set_source(
        "scripts/user.luau",
        "--!strict\nlocal Lib = require(\"./lib\")\nlocal bad = Lib.ping(\n",
    );
    assert!(matches!(
        a.plan_rename("scripts/lib.luau", 2, 13, "pong", None),
        Err(RenameBlocked::SyntaxErrorInAffectedFile { ref module, .. }) if module == "scripts/user.luau"
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_blocks_shadowing_capture_and_member_collisions() {
    let dir = folder("blocks-conflicts");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    let mut a = Analysis::new(&dir, Solver::Old).unwrap();

    // 1. Outer local shadowed by inner local: `x -> y`.
    a.set_source(
        "scripts/s1.luau",
        "--!strict\nlocal x = 1\nlocal function f(): number\n    local y = 2\n    return x + y\nend\nreturn f()\n",
    );
    assert!(matches!(
        a.plan_rename("scripts/s1.luau", 1, 6, "y", None),
        Err(RenameBlocked::ShadowingOrCaptureConflict { .. })
    ));

    // 2. Inner local capturing outer local: `x -> y`.
    a.set_source(
        "scripts/s2.luau",
        "--!strict\nlocal y = 1\nlocal function f(): number\n    local x = 2\n    return x + y\nend\nreturn f()\n",
    );
    assert!(matches!(
        a.plan_rename("scripts/s2.luau", 3, 10, "y", None),
        Err(RenameBlocked::ShadowingOrCaptureConflict { .. })
    ));

    // 3. Same-block local collision even without overlapping liveness: `x -> y`.
    a.set_source(
        "scripts/s3.luau",
        "--!strict\nlocal x = 1\nprint(x)\nlocal y = 2\nprint(y)\n",
    );
    assert!(matches!(
        a.plan_rename("scripts/s3.luau", 1, 6, "y", None),
        Err(RenameBlocked::ShadowingOrCaptureConflict { .. })
    ));

    // 4. Duplicate function parameter: `a -> b`.
    a.set_source(
        "scripts/s4.luau",
        "--!strict\nlocal function f(a: number, b: number): number\n    return a + b\nend\nreturn f(1, 2)\n",
    );
    assert!(matches!(
        a.plan_rename("scripts/s4.luau", 1, 17, "b", None),
        Err(RenameBlocked::ShadowingOrCaptureConflict { .. })
    ));

    // 5. Local hijacking built-in global `print` inside closure: `x -> print`.
    a.set_source(
        "scripts/s5.luau",
        "--!strict\nlocal x = 1\nlocal function f()\n    print(x)\nend\nf()\n",
    );
    assert!(matches!(
        a.plan_rename("scripts/s5.luau", 1, 6, "print", None),
        Err(RenameBlocked::ShadowingOrCaptureConflict { .. })
    ));

    // 6. Module global colliding with built-in global / existing module global / inner local.
    a.set_source(
        "scripts/s6.luau",
        "SCORE = 1\nLIVES = 3\nlocal function f()\n    local pts = 2\n    return SCORE + pts + LIVES\nend\nreturn f()\n",
    );
    assert!(matches!(
        a.plan_rename("scripts/s6.luau", 0, 0, "print", None),
        Err(RenameBlocked::ShadowingOrCaptureConflict { .. })
    ));
    assert!(matches!(
        a.plan_rename("scripts/s6.luau", 0, 0, "LIVES", None),
        Err(RenameBlocked::MemberCollision { .. })
    ));
    assert!(matches!(
        a.plan_rename("scripts/s6.luau", 0, 0, "pts", None),
        Err(RenameBlocked::ShadowingOrCaptureConflict { .. })
    ));

    // 7. Table member collision (literal & method & cross-file re-export).
    a.set_source(
        "scripts/s7.luau",
        "--!strict\nlocal M = { a = 1, b = 2 }\nreturn M.a + M.b\n",
    );
    assert!(matches!(
        a.plan_rename("scripts/s7.luau", 1, 12, "b", None),
        Err(RenameBlocked::MemberCollision { .. })
    ));

    std::fs::write(
        dir.join("scripts/core.luau"),
        "--!strict\nlocal Core = {}\nfunction Core.a(): number return 1 end\nreturn Core\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/mid.luau"),
        "--!strict\nlocal Core = require(\"./core\")\nreturn { a = Core.a, b = 2 }\n",
    )
    .unwrap();
    a.notify_disk_change("scripts/core.luau");
    a.notify_disk_change("scripts/mid.luau");
    assert!(matches!(
        a.plan_rename("scripts/core.luau", 2, 14, "b", None),
        Err(RenameBlocked::MemberCollision { .. })
    ));

    // Cross-file collision with an unedited dependent that defines `M.c` on an aliased table.
    std::fs::write(
        dir.join("scripts/core2.luau"),
        "local Core2 = {}\nfunction Core2.a() return 1 end\nreturn Core2\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/extender.luau"),
        "local Core2 = require(\"./core2\")\nfunction Core2.c() return 2 end\nreturn Core2.c()\n",
    )
    .unwrap();
    a.notify_disk_change("scripts/core2.luau");
    a.notify_disk_change("scripts/extender.luau");
    assert!(matches!(
        a.plan_rename("scripts/core2.luau", 1, 15, "c", None),
        Err(RenameBlocked::MemberCollision { .. })
    ));

    // 8. Type alias collisions (same scope, outer shadowing, built-in type).
    a.set_source(
        "scripts/s8.luau",
        "\
--!strict
type A = number
type B = string
local function f(): string
    type C = number
    local x: B = \"hi\"
    local y: C = 1
    return x .. tostring(y)
end
local a: A = 1
return f() .. tostring(a)
",
    );
    assert!(matches!(
        a.plan_rename("scripts/s8.luau", 1, 5, "B", None),
        Err(RenameBlocked::MemberCollision { .. })
    ));
    assert!(matches!(
        a.plan_rename("scripts/s8.luau", 1, 5, "string", None),
        Err(RenameBlocked::ShadowingOrCaptureConflict { .. })
    ));
    assert!(matches!(
        a.plan_rename("scripts/s8.luau", 4, 9, "B", None),
        Err(RenameBlocked::ShadowingOrCaptureConflict { .. })
    ));

    // 9. Virtual-snapshot safety net: renaming a local to `typeof` when `typeof(...)` is used
    //    hijacks the built-in, and renaming a field on a structurally-matched type alias when
    //    an unannotated table literal is passed in would introduce a new type error — both are
    //    caught by virtual-snapshot re-verification!
    a.set_source(
        "scripts/s9.luau",
        "--!strict\nlocal val = 1\nlocal function f(): string\n    return typeof(val)\nend\nreturn f()\n",
    );
    assert!(matches!(
        a.plan_rename("scripts/s9.luau", 1, 6, "typeof", None),
        Err(RenameBlocked::ShadowingOrCaptureConflict { .. })
    ));

    a.set_source(
        "scripts/s10.luau",
        "--!strict\ntype Boxed = { x: number }\nlocal function take(b: Boxed): number\n    return b.x\nend\nlocal raw = { x = 1 }\nreturn take(raw)\n",
    );
    let struct_res = a.plan_rename("scripts/s10.luau", 1, 15, "px", None);
    assert!(
        matches!(struct_res, Err(RenameBlocked::VerificationFailed { .. })),
        "structural type mismatch after partial rename must be blocked by virtual verification: {struct_res:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_preserves_utf8_bom_crlf_unicode_and_hashes_content() {
    let dir = folder("unicode-bom-crlf");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();

    // Closed file on disk with UTF-8 BOM + CRLF + Cyrillic/CJK/emoji before identifier on same line!
    let lib_raw = "\u{feff}--!strict\r\n-- Привет 🌍 日本語\r\nlocal Lib = {}\r\nlocal _tag = \"Привет 🌍 日本語\"; function Lib.compute(n: number): number\r\n    return n + #_tag\r\nend\r\nreturn Lib\r\n";
    // Open file in memory with UTF-8 BOM + CRLF + multi-byte UTF-8 on same line!
    let app_raw = "\u{feff}--!strict\r\nlocal Lib = require(\"./lib\")\r\nlocal _lbl = \"Дверь 🚪\"; return Lib.compute(7) + #_lbl\r\n";

    std::fs::write(dir.join("scripts/lib.luau"), lib_raw.as_bytes()).unwrap();
    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    a.set_source("scripts/app.luau", app_raw);

    // Byte column of `compute` on line 3 in `scripts/lib.luau` (BOM-stripped):
    let lib_body = lib_raw.strip_prefix('\u{feff}').unwrap();
    let lib_line3 = lib_body.split('\n').nth(3).unwrap();
    let lib_col = lib_line3.find("compute").unwrap() as u32;

    let plan = a
        .plan_rename("scripts/lib.luau", 3, lib_col, "evaluate", None)
        .unwrap();
    assert!(plan.is_cross_file);
    assert_eq!(plan.files.len(), 2);

    let f_app = plan
        .files
        .iter()
        .find(|f| f.module == "scripts/app.luau")
        .unwrap();
    let f_lib = plan
        .files
        .iter()
        .find(|f| f.module == "scripts/lib.luau")
        .unwrap();
    assert!(f_app.from_open_buffer);
    assert!(!f_lib.from_open_buffer);
    assert_eq!(
        f_app.base_hash,
        engine_core::hash::state_hash64(app_raw.as_bytes())
    );
    assert_eq!(
        f_lib.base_hash,
        engine_core::hash::state_hash64(lib_raw.as_bytes())
    );

    let new_lib = apply_text_edits(lib_raw, &f_lib.edits).unwrap();
    let new_app = apply_text_edits(app_raw, &f_app.edits).unwrap();

    // Exact BOM, CRLF, and Unicode preservation.
    assert!(new_lib.starts_with('\u{feff}'));
    assert!(new_app.starts_with('\u{feff}'));
    assert_eq!(
        new_lib.matches("\r\n").count(),
        lib_raw.matches("\r\n").count()
    );
    assert_eq!(
        new_app.matches("\r\n").count(),
        app_raw.matches("\r\n").count()
    );
    assert_eq!(new_lib, lib_raw.replace("compute", "evaluate"));
    assert_eq!(new_app, app_raw.replace("compute", "evaluate"));

    // Edited files type-check with zero errors.
    std::fs::write(dir.join("scripts/lib.luau"), new_lib.as_bytes()).unwrap();
    a.notify_disk_change("scripts/lib.luau");
    a.set_source("scripts/app.luau", &new_app);
    assert!(a.check("scripts/lib.luau").is_empty());
    assert!(a.check("scripts/app.luau").is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_virtual_overlay_never_mutates_analyzer_state() {
    let dir = folder("overlay-hygiene");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("scripts/lib.luau"),
        "--!strict\nlocal Lib = {}\nfunction Lib.ping(): number return 1 end\nreturn Lib\n",
    )
    .unwrap();
    let app_unsaved =
        "--!strict\nlocal Lib = require(\"./lib\")\nlocal a = Lib.ping()\nreturn a + Lib.ping()\n";
    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    a.set_source("scripts/app.luau", app_unsaved);

    let refs_before = a.references("scripts/lib.luau", 2, 13).unwrap();

    // Successful plan must leave analyzer untouched.
    let ok = a
        .plan_rename("scripts/lib.luau", 2, 13, "pong", None)
        .unwrap();
    assert_eq!(ok.files.len(), 2);
    assert_eq!(
        a.references("scripts/lib.luau", 2, 13).unwrap(),
        refs_before
    );
    assert_eq!(a.index.open_source("scripts/app.luau"), Some(app_unsaved));
    assert_eq!(a.index.open_source("scripts/lib.luau"), None);

    // Blocked plan (virtual-snapshot failure) must also leave analyzer untouched.
    a.set_source(
        "scripts/s.luau",
        "--!strict\nlocal y = 1\nlocal function f(): number\n    local x = 2\n    return x + y\nend\nreturn f()\n",
    );
    let s_refs_before = a.references("scripts/s.luau", 3, 10).unwrap();
    assert!(a.plan_rename("scripts/s.luau", 3, 10, "y", None).is_err());
    assert_eq!(
        a.references("scripts/s.luau", 3, 10).unwrap(),
        s_refs_before
    );

    // Cancellation token stops immediately.
    let cancel = AtomicBool::new(true);
    assert_eq!(
        a.plan_rename("scripts/lib.luau", 2, 13, "pong", Some(&cancel)),
        Err(RenameBlocked::Cancelled)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Synthetic 200-script and 1,000-script benchmark for `plan_rename` (ADR 0128 §6):
/// `cargo test --release -p engine_luau_analysis measure_rename_scale -- --ignored --nocapture`
#[test]
#[ignore = "a measurement"]
#[allow(clippy::print_stdout)]
fn measure_rename_scale() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    for count in [200usize, 1000usize] {
        let dir = folder(&format!("rename-scale-{count}"));
        std::fs::create_dir_all(dir.join("scripts/lib")).unwrap();
        std::fs::create_dir_all(dir.join("scripts/features")).unwrap();
        std::fs::write(dir.join(".luaurc"), r#"{"aliases":{"Lib":"scripts/lib"}}"#).unwrap();
        std::fs::write(
            dir.join("scripts/lib/core.luau"),
            "--!strict\nexport type Config = { weight: number }\nlocal Core = {}\nfunction Core.compute(x: number, cfg: Config): number\n    return x * cfg.weight\nend\nreturn Core\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("scripts/lib/mid.luau"),
            "--!strict\nlocal Core = require(\"./core\")\nreturn { core = Core, compute = Core.compute }\n",
        )
        .unwrap();
        for i in 0..count {
            let body = if i % 10 == 0 {
                format!(
                    "--!strict\nlocal Core = require(\"@lib/core\")\nlocal function step_{i}(v: number): number\n    local c: Core.Config = {{ weight = 1.5 }}\n    return Core.compute(v, c)\nend\nreturn {{ step = step_{i} }}\n"
                )
            } else if i % 10 == 1 {
                format!(
                    "--!strict\nlocal Mid = require(\"@lib/mid\")\nlocal function step_{i}(v: number): number\n    local x = v + 1\n    return Mid.compute(x, {{ weight = 2.0 }})\nend\nreturn {{ step = step_{i} }}\n"
                )
            } else {
                format!(
                    "--!strict\nlocal LocalMod = {{ compute = function(v: number): number return v + {i} end }}\nlocal function helper_{i}(a: number): number\n    local total = LocalMod.compute(a)\n    return total * 2\nend\nreturn {{ run = helper_{i} }}\n"
                )
            };
            std::fs::write(dir.join(format!("scripts/features/m{i:04}.luau")), body).unwrap();
        }

        let mut a = Analysis::new(&dir, Solver::Old).unwrap();

        // Cold cross-file `plan_rename` (includes virtual-snapshot re-verification!).
        let t_cold = Instant::now();
        let cold = a
            .plan_rename("scripts/lib/core.luau", 3, 14, "evaluate", None)
            .unwrap();
        let cold_t = t_cold.elapsed();
        let expected_files = (count / 10) * 2 + 2;
        assert_eq!(cold.files.len(), expected_files);

        // Warm cross-file `plan_rename` (5 iterations -> median & p95).
        let mut warm_cross = Vec::new();
        for _ in 0..5 {
            let t = Instant::now();
            let p = a
                .plan_rename("scripts/lib/core.luau", 3, 14, "evaluate", None)
                .unwrap();
            warm_cross.push(t.elapsed());
            assert_eq!(p.files.len(), expected_files);
        }
        warm_cross.sort();

        // Warm single-file local `plan_rename` (10 iterations).
        let mut warm_local = Vec::new();
        for _ in 0..10 {
            let t = Instant::now();
            let p = a
                .plan_rename("scripts/features/m0002.luau", 3, 10, "sum_val", None)
                .unwrap();
            warm_local.push(t.elapsed());
            assert_eq!(p.files.len(), 1);
            assert_eq!(p.modules_searched, 1);
        }
        warm_local.sort();

        // Cancellation latency during cold cross-file `plan_rename`.
        let mut a_cancel = Analysis::new(&dir, Solver::Old).unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let flag_t = Arc::clone(&flag);
        let cancel_at = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let cancel_at_t = Arc::clone(&cancel_at);
        let handle = std::thread::spawn(move || {
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(2) {
                std::hint::spin_loop();
            }
            *cancel_at_t.lock().unwrap() = Some(Instant::now());
            flag_t.store(true, Ordering::Relaxed);
        });
        let cancelled =
            a_cancel.plan_rename("scripts/lib/core.luau", 3, 14, "evaluate", Some(&flag));
        let stop_t = Instant::now();
        handle.join().unwrap();
        let cancel_lag = cancel_at
            .lock()
            .unwrap()
            .map(|t| stop_t.saturating_duration_since(t));

        println!(
            "[rename {count} scripts] cold_cross={cold_t:?} (files={}/{} edits={}) \
             warm_cross_med={:?} warm_cross_p95={:?} warm_local_med={:?} \
             cancelled={} cancel_lag={cancel_lag:?}",
            cold.files.len(),
            count + 2,
            cold.files.iter().map(|f| f.edits.len()).sum::<usize>(),
            warm_cross[warm_cross.len() / 2],
            warm_cross[warm_cross.len() - 1],
            warm_local[warm_local.len() / 2],
            cancelled == Err(RenameBlocked::Cancelled),
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
