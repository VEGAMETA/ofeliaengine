use super::*;

fn folder(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ofelia-luau-analysis-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn type_errors_syntax_errors_and_lint_findings_are_placed() {
    let dir = folder("found");
    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    a.set_source(
        "door.luau",
        "--!strict\nlocal speed: number = \"fast\"\nreturn speed\n",
    );
    let found = a.check("door.luau");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].severity, Severity::Error);
    // The old solver places it on the statement; the range ends in its line.
    assert_eq!((found[0].start.0, found[0].end.0), (1, 1), "{found:?}");
    assert!(found[0].end.1 > found[0].start.1);
    assert!(found[0].message.contains("string"), "{}", found[0].message);
    // A syntax error.
    a.set_source("door.luau", "local x = = 2\n");
    let found = a.check("door.luau");
    assert!(
        found
            .iter()
            .any(|d| d.severity == Severity::Error && d.start.0 == 0),
        "{found:?}"
    );
    // A lint warning, named.
    a.set_source("door.luau", "local unused = 1\nreturn nil\n");
    let found = a.check("door.luau");
    assert!(
        found
            .iter()
            .any(|d| d.severity == Severity::Warning && d.message.starts_with("LocalUnused")),
        "{found:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn requires_resolve_by_string_from_memory_and_the_folder() {
    let dir = folder("require");
    std::fs::create_dir_all(dir.join("shared")).unwrap();
    // On disk only: read when required.
    std::fs::write(
        dir.join("shared/math.luau"),
        "--!strict\nlocal M = {}\nfunction M.double(n: number): number\n    return n * 2\nend\nreturn M\n",
    )
    .unwrap();
    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    a.set_source(
        "scripts/door.luau",
        "--!strict\nlocal M = require(\"../shared/math\")\nlocal d: number = M.double(\"two\")\nreturn d\n",
    );
    let found = a.check("scripts/door.luau");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].start.0, 2, "the call's line");
    // Fixed in memory: nothing found.
    a.set_source(
        "scripts/door.luau",
        "--!strict\nlocal M = require(\"../shared/math\")\nlocal d: number = M.double(2)\nreturn d\n",
    );
    assert_eq!(a.check("scripts/door.luau"), []);
    // A module that is not there.
    a.set_source(
        "scripts/door.luau",
        "--!strict\nlocal M = require(\"./missing\")\nreturn M\n",
    );
    assert!(!a.check("scripts/door.luau").is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn definitions_give_every_module_the_engines_names() {
    let dir = folder("definitions");
    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    a.add_definitions(
        "engine",
        "declare function engine_log(message: string): ()\n",
    )
    .unwrap();
    a.set_source(
        "door.luau",
        "--!strict\nengine_log(\"open\")\nengine_log(42)\n",
    );
    let found = a.check("door.luau");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].start.0, 2);
    let broken = a.add_definitions("broken", "declare function (: string\n");
    assert!(broken.is_err(), "{broken:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn completions_and_types_come_from_the_checked_module() {
    for solver in [Solver::New, Solver::Old] {
        let dir = folder("complete");
        let mut a = Analysis::new(&dir, solver).unwrap();
        let text = "--!strict\nlocal Door = { speed = 2.5, open_angle = 90 }\nfunction Door.open(self, by: number): number\n    return by\nend\nlocal n = Door.\nreturn Door\n";
        a.set_source("door.luau", text);
        let _ = a.check("door.luau");
        // After `Door.`: its fields and its function.
        let found = a.complete("door.luau", 5, 15);
        let labels: Vec<&str> = found.iter().map(|c| c.label.as_str()).collect();
        for field in ["open", "open_angle", "speed"] {
            assert!(labels.contains(&field), "{solver:?}: {labels:?}");
        }
        assert!(
            found.iter().all(|c| c.kind == CompletionKind::Property),
            "{solver:?}: {found:?}"
        );
        let speed = found.iter().find(|c| c.label == "speed").unwrap();
        assert_eq!(speed.detail, "number");
        // What `by` is where it is used and where it is declared, and `Door` where it is.
        assert_eq!(
            a.type_at("door.luau", 3, 12).as_deref(),
            Some("number"),
            "{solver:?}"
        );
        assert_eq!(
            a.type_at("door.luau", 2, 26).as_deref(),
            Some("number"),
            "{solver:?}"
        );
        let door = a.type_at("door.luau", 1, 7).unwrap_or_default();
        assert!(door.contains("speed"), "{solver:?}: {door}");
        // On a line of its own: the locals and the keywords, `Door` among them.
        a.set_source(
            "door.luau",
            "--!strict\nlocal Door = { speed = 2.5 }\n\nreturn Door\n",
        );
        let _ = a.check("door.luau");
        let found = a.complete("door.luau", 2, 0);
        assert!(
            found.iter().any(|c| c.label == "Door"),
            "{solver:?}: {found:?}"
        );
        assert!(
            found
                .iter()
                .any(|c| c.label == "local" && c.kind == CompletionKind::Keyword)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn definitions_are_found_in_the_module_and_across_requires() {
    for solver in [Solver::New, Solver::Old] {
        let dir = folder("definition");
        std::fs::create_dir_all(dir.join("shared")).unwrap();
        std::fs::write(
            dir.join("shared/math.luau"),
            "local M = {}\nfunction M.double(n: number): number\n    return n * 2\nend\nreturn M\n",
        )
        .unwrap();
        let mut a = Analysis::new(&dir, solver).unwrap();
        a.set_source(
            "door.luau",
            "local M = require(\"./shared/math\")\nlocal speed = 2\nreturn M.double(speed)\n",
        );
        let _ = a.check("door.luau");
        // `speed` where it is used: its local.
        assert_eq!(
            a.definition("door.luau", 2, 17),
            Some((String::from("door.luau"), 1, 6)),
            "{solver:?}"
        );
        // `double` of the required module: there.
        let (module, line, _) = a.definition("door.luau", 2, 11).unwrap();
        assert_eq!(
            (module.as_str(), line),
            ("shared/math.luau", 1),
            "{solver:?}"
        );
        // `print`, Luau's own: nowhere in the project.
        a.set_source("door.luau", "print(1)\n");
        let _ = a.check("door.luau");
        assert_eq!(a.definition("door.luau", 0, 2), None, "{solver:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_calls_signature_shows_the_argument_being_written() {
    for solver in [Solver::New, Solver::Old] {
        let dir = folder("signature");
        let mut a = Analysis::new(&dir, solver).unwrap();
        a.set_source(
            "door.luau",
            "local function open(by: number, speed: number): boolean\n    return by > speed\nend\nlocal ok = open(1, 2)\nreturn ok\n",
        );
        let _ = a.check("door.luau");
        // In `open(1, 2)`: the second argument.
        let (text, (start, end)) = a.signature("door.luau", 3, 19).unwrap();
        assert_eq!(
            text, "open(by: number, speed: number): boolean",
            "{solver:?}"
        );
        assert_eq!(&text[start..end], "speed: number", "{solver:?}");
        let (_, (start, end)) = a.signature("door.luau", 3, 16).unwrap();
        assert_eq!(&text[start..end], "by: number", "{solver:?}");
        // Outside the parentheses: none.
        assert_eq!(a.signature("door.luau", 3, 3), None, "{solver:?}");
        assert_eq!(
            a.signature("door.luau", 3, 21),
            None,
            "after `)`: {solver:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn the_new_solver_finds_the_same() {
    let dir = folder("new");
    let mut a = Analysis::new(&dir, Solver::New).unwrap();
    a.set_source(
        "door.luau",
        "--!strict\nlocal speed: number = \"fast\"\nreturn speed\n",
    );
    let found = a.check("door.luau");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].start.0, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What a check costs: `cargo test --release -p engine_luau_analysis measure_checks --
/// --ignored --nocapture`.
#[test]
#[ignore = "a measurement"]
#[allow(clippy::print_stdout)]
fn measure_checks() {
    use std::time::Instant;
    let dir = folder("measure");
    let door = "local Door{i} = {}\nDoor{i}.speed = 2.5\nfunction Door{i}.on_tick(self, dt: number)\n    local near = self.angle < 3\n    if near and self.angle < 90 then\n        self.angle = math.min(self.angle + Door{i}.speed * dt * 60, 90)\n    elseif not near and self.angle > 0 then\n        self.angle = math.max(self.angle - Door{i}.speed * dt * 60, 0)\n    end\n    print(`{{self.name}} at {{self.angle}}`)\nend\n";
    let text: String = (0..20)
        .map(|i| door.replace("{i}", &i.to_string()))
        .collect();
    for solver in [Solver::Old, Solver::New] {
        let t = Instant::now();
        let mut a = Analysis::new(&dir, solver).unwrap();
        let start = t.elapsed();
        let mut times = Vec::new();
        for k in 0..20 {
            // An edit each time, as typing makes.
            a.set_source("door.luau", &format!("{text}-- {k}\n"));
            let t = Instant::now();
            let found = a.check("door.luau");
            times.push(t.elapsed());
            assert!(found.iter().all(|d| d.severity == Severity::Warning) || !found.is_empty());
        }
        times.sort();
        println!(
            "{solver:?}: started in {start:?}; a check of {} lines after an edit: median {:?}, \
             slowest {:?}",
            text.lines().count(),
            times[times.len() / 2],
            times[times.len() - 1]
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn references_locals_closures_and_shadowing() {
    let dir = folder("refs-locals");
    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    let src = "\
--!strict
local x = 1
local function bump(step: number): number
    local y = x + step
    local function inner(): number
        local x = 10
        return x + y
    end
    x = x + inner()
    return x
end
for i = 1, 3 do
    bump(i)
end
return x
";
    a.set_source("scripts/a.luau", src);
    // Outer `x` at line 1, col 6 (`local x = 1`).
    let rep = a.references("scripts/a.luau", 1, 6).unwrap();
    assert_eq!(rep.kind, SymbolKind::Local);
    assert_eq!(rep.symbol, "x");
    assert_eq!(rep.modules_searched, 1, "locals stay single-module");
    assert!(!rep.ambiguous);
    let lines: Vec<u32> = rep.references.iter().map(|r| r.start.0).collect();
    // Lines 1 (`local x`), 3 (`x + step`), 8 (`x =` and `x +`), 9 (`return x`), 14 (`return x`).
    // Must NOT include shadowed lines 5 (`local x = 10`) or 6 (`return x + y`).
    assert_eq!(lines, vec![1, 3, 8, 8, 9, 14], "{rep:#?}");
    assert_eq!(rep.references[0].kind, ReferenceKind::Definition);
    assert_eq!(rep.references[2].kind, ReferenceKind::Write);

    // Shadowed inner `x` at line 5, col 14.
    let inner = a.references("scripts/a.luau", 5, 14).unwrap();
    let inner_lines: Vec<u32> = inner.references.iter().map(|r| r.start.0).collect();
    assert_eq!(inner_lines, vec![5, 6], "{inner:#?}");

    // `local function bump` at line 2, col 15 -> def + call on line 12.
    let fn_rep = a.references("scripts/a.luau", 2, 15).unwrap();
    let fn_lines: Vec<u32> = fn_rep.references.iter().map(|r| r.start.0).collect();
    assert_eq!(fn_lines, vec![2, 12], "{fn_rep:#?}");

    // Loop variable `i` at line 11, col 4 -> def + arg on line 12.
    let loop_rep = a.references("scripts/a.luau", 11, 4).unwrap();
    let loop_lines: Vec<u32> = loop_rep.references.iter().map(|r| r.start.0).collect();
    assert_eq!(loop_lines, vec![11, 12], "{loop_rep:#?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn references_globals_are_isolated_per_module() {
    let dir = folder("refs-globals");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("scripts/a.luau"),
        "score = 1\nscore = score + 1\nlocal function f()\n    local score = 99\n    return score\nend\nreturn score\n",
    )
    .unwrap();
    std::fs::write(dir.join("scripts/b.luau"), "score = 2\nreturn score\n").unwrap();

    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    let rep = a.references("scripts/a.luau", 0, 1).unwrap();
    assert_eq!(rep.kind, SymbolKind::Global);
    assert_eq!(rep.symbol, "score");
    assert_eq!(rep.modules_searched, 1);
    assert!(
        rep.references.iter().all(|r| r.module == "scripts/a.luau"),
        "module globals must stay isolated: {rep:#?}"
    );
    let lines: Vec<u32> = rep.references.iter().map(|r| r.start.0).collect();
    assert_eq!(lines, vec![0, 1, 1, 6], "{rep:#?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn references_properties_aliases_reexports_and_metatables() {
    let dir = folder("refs-props");
    std::fs::create_dir_all(dir.join("scripts/shared")).unwrap();
    std::fs::write(
        dir.join(".luaurc"),
        r#"{"aliases":{"Shared":"scripts/shared"}}"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/shared/math.luau"),
        "--!strict\nlocal M = {}\nfunction M.double(n: number): number\n    return n * 2\nend\nreturn M\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/shared/reexport.luau"),
        "--!strict\nlocal M = require(\"./math\")\nreturn { mod = M, double = M.double }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/user.luau"),
        "--!strict\nlocal R = require(\"@shared/reexport\")\nlocal A = R.mod\nlocal x = A.double(2)\nlocal y = R.double(3)\nreturn x + y\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/unrelated.luau"),
        "--!strict\nlocal Other = { double = function(n: number): number return n end }\nreturn Other.double(1)\n",
    )
    .unwrap();

    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    // Start from definition `M.double` in `scripts/shared/math.luau` (line 2, col 11).
    let rep = a.references("scripts/shared/math.luau", 2, 11).unwrap();
    assert_eq!(rep.kind, SymbolKind::Property);
    assert_eq!(rep.symbol, "double");
    assert!(!rep.ambiguous, "{rep:#?}");
    let sites: Vec<(&str, u32)> = rep
        .references
        .iter()
        .map(|r| (r.module.as_str(), r.start.0))
        .collect();
    assert!(
        sites.contains(&("scripts/shared/math.luau", 2)),
        "{sites:?}"
    );
    assert!(
        sites.contains(&("scripts/shared/reexport.luau", 2)),
        "{sites:?}"
    );
    assert!(sites.contains(&("scripts/user.luau", 3)), "{sites:?}");
    assert!(sites.contains(&("scripts/user.luau", 4)), "{sites:?}");
    assert!(
        !sites.iter().any(|(m, _)| *m == "scripts/unrelated.luau"),
        "unrelated table field `double` must not match: {sites:?}"
    );

    // Same result starting from alias call `A.double` in `scripts/user.luau` (line 3, col 13).
    let from_use = a.references("scripts/user.luau", 3, 13).unwrap();
    let use_sites: Vec<(&str, u32)> = from_use
        .references
        .iter()
        .map(|r| (r.module.as_str(), r.start.0))
        .collect();
    assert_eq!(sites, use_sites, "{from_use:#?}");

    // OOP metatable (`__index = Counter`) method and typed instance field across files.
    std::fs::write(
        dir.join("scripts/counter.luau"),
        "--!strict\nlocal Counter = {}\nCounter.__index = Counter\ntype CounterData = { count: number }\nexport type Counter = typeof(setmetatable({} :: CounterData, Counter))\nfunction Counter.new(): Counter\n    return setmetatable({ count = 0 } :: CounterData, Counter)\nend\nfunction Counter.bump(self: Counter)\n    self.count += 1\nend\nreturn Counter\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/use_counter.luau"),
        "--!strict\nlocal Counter = require(\"./counter\")\nlocal c = Counter.new()\nc:bump()\nreturn c.count\n",
    )
    .unwrap();
    a.notify_disk_change("scripts/counter.luau");
    a.notify_disk_change("scripts/use_counter.luau");

    let bump = a.references("scripts/counter.luau", 8, 17).unwrap();
    let bump_sites: Vec<(&str, u32)> = bump
        .references
        .iter()
        .map(|r| (r.module.as_str(), r.start.0))
        .collect();
    assert!(
        bump_sites.contains(&("scripts/counter.luau", 8)),
        "{bump_sites:?}"
    );
    assert!(
        bump_sites.contains(&("scripts/use_counter.luau", 3)),
        "{bump_sites:?}"
    );

    let count = a.references("scripts/counter.luau", 6, 28).unwrap();
    let count_sites: Vec<(&str, u32)> = count
        .references
        .iter()
        .map(|r| (r.module.as_str(), r.start.0))
        .collect();
    assert!(
        count_sites.contains(&("scripts/counter.luau", 3)),
        "{count_sites:?}"
    );
    assert!(
        count_sites.contains(&("scripts/counter.luau", 6)),
        "{count_sites:?}"
    );
    assert!(
        count_sites.contains(&("scripts/counter.luau", 9)),
        "{count_sites:?}"
    );
    assert!(
        count_sites.contains(&("scripts/use_counter.luau", 4)),
        "{count_sites:?}"
    );
    assert!(
        count
            .references
            .iter()
            .any(|r| r.module == "scripts/counter.luau"
                && r.start.0 == 9
                && r.kind == ReferenceKind::Write),
        "compound assignment `self.count += 1` must be classified as Write: {count:#?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn references_types_exports_shadowing_and_prefix() {
    let dir = folder("refs-types");
    std::fs::create_dir_all(dir.join("scripts/shared")).unwrap();
    std::fs::write(
        dir.join("scripts/shared/types.luau"),
        "--!strict\nexport type Point = { x: number, y: number }\ntype Secret = number\nlocal s: Secret = 1\nlocal p: Point = { x = s, y = 2 }\nreturn { origin = p }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/consumer.luau"),
        "--!strict\nlocal Types = require(\"./shared/types\")\nlocal p: Types.Point = { x = 10, y = 20 }\nlocal function inner()\n    type Point = string\n    local q: Point = \"hi\"\n    return q\nend\nreturn p.x\n",
    )
    .unwrap();

    let mut a = Analysis::new(&dir, Solver::Old).unwrap();

    // Private `type Secret`: single file only.
    let secret = a.references("scripts/shared/types.luau", 2, 5).unwrap();
    assert_eq!(secret.kind, SymbolKind::Type);
    assert_eq!(secret.modules_searched, 1);
    assert_eq!(secret.references.len(), 2, "{secret:#?}");

    // Exported `export type Point`: cross-file, ignores shadowed local `type Point = string`.
    let point = a.references("scripts/shared/types.luau", 1, 12).unwrap();
    assert_eq!(point.kind, SymbolKind::Type);
    let sites: Vec<(&str, u32)> = point
        .references
        .iter()
        .map(|r| (r.module.as_str(), r.start.0))
        .collect();
    assert_eq!(
        sites,
        vec![
            ("scripts/consumer.luau", 2),
            ("scripts/shared/types.luau", 1),
            ("scripts/shared/types.luau", 4),
        ],
        "{point:#?}"
    );

    // Cursor on `Types` in `Types.Point` -> resolves to `local Types` in `consumer.luau`.
    let pref = a.references("scripts/consumer.luau", 2, 10).unwrap();
    assert_eq!(pref.kind, SymbolKind::Local);
    assert_eq!(pref.symbol, "Types");
    let pref_lines: Vec<u32> = pref.references.iter().map(|r| r.start.0).collect();
    assert_eq!(pref_lines, vec![1, 2], "{pref:#?}");

    // Property `x` defined in `export type Point = { x: number, ... }`.
    let x_rep = a.references("scripts/shared/types.luau", 1, 22).unwrap();
    assert_eq!(x_rep.kind, SymbolKind::Property);
    let x_sites: Vec<(&str, u32)> = x_rep
        .references
        .iter()
        .map(|r| (r.module.as_str(), r.start.0))
        .collect();
    assert!(
        x_sites.contains(&("scripts/shared/types.luau", 1)),
        "{x_sites:?}"
    );
    assert!(
        x_sites.contains(&("scripts/shared/types.luau", 4)),
        "{x_sites:?}"
    );
    assert!(
        x_sites.contains(&("scripts/consumer.luau", 2)),
        "{x_sites:?}"
    );
    assert!(
        x_sites.contains(&("scripts/consumer.luau", 8)),
        "{x_sites:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn references_ambiguous_union_sets_ambiguous_flag() {
    let dir = folder("refs-ambiguous");
    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    a.set_source(
        "scripts/u.luau",
        "--!strict\ntype A = { id: number }\ntype B = { id: number }\nlocal function f(u: A | B): number\n    return u.id\nend\nreturn f\n",
    );
    let rep = a.references("scripts/u.luau", 4, 13).unwrap();
    assert_eq!(rep.kind, SymbolKind::Property);
    assert!(
        rep.ambiguous,
        "multi-branch union property must be flagged ambiguous: {rep:#?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn references_components_props_hooks_and_potential_dynamic() {
    let dir = folder("refs-components");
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
    self.speed = self.speed + dt
    self:after(1.0, \"close\")
end
function Door.open(self: Self)
    self.speed = self.speed + 1
end
function Door.close(self: Self)
    local k = self[\"speed\"]
    return k
end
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
return { pull = pull }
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
    function after(self, seconds: number, hook: string): ()
end
export type Script<P> = P & ScriptSelf
type ScriptComponent<P> = {
    name: string,
    props: P,
    on_tick: ((self: P & ScriptSelf, dt: number) -> ())?,
    [string]: any,
}
declare function component<P>(name: string, props: P): ScriptComponent<P>
";

    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    a.add_definitions("@ofelia", defs).unwrap();

    // `speed` on `component("Door", { speed = 2.0 })` (line 2, col 5):
    // must match `{ speed = 2.0 }`, `self.speed` in `door.luau`, AND `e.Door.speed` in `lever.luau`,
    // while `self["speed"]` goes strictly to `potential_dynamic`.
    let speed = a.references("scripts/door.luau", 2, 5).unwrap();
    assert_eq!(speed.kind, SymbolKind::Property);
    let sites: Vec<(&str, u32)> = speed
        .references
        .iter()
        .map(|r| (r.module.as_str(), r.start.0))
        .collect();
    assert!(sites.contains(&("scripts/door.luau", 2)), "{speed:#?}");
    assert!(sites.contains(&("scripts/door.luau", 6)), "{speed:#?}");
    assert!(sites.contains(&("scripts/door.luau", 10)), "{speed:#?}");
    assert!(sites.contains(&("scripts/lever.luau", 2)), "{speed:#?}");
    assert!(
        speed
            .potential_dynamic
            .iter()
            .any(|r| r.module == "scripts/door.luau" && r.start.0 == 13),
        "bracket string lookup must land in potential_dynamic: {speed:#?}"
    );
    assert!(
        !speed
            .references
            .iter()
            .any(|r| r.module == "scripts/door.luau" && r.start.0 == 13),
        "dynamic match must never pollute semantic references"
    );

    // Symmetric check: starting from `e.Door.speed` in `scripts/lever.luau` (line 2, col 12)
    // must also find `{ speed = 2.0 }` and `self.speed` in `scripts/door.luau`!
    let from_extern = a.references("scripts/lever.luau", 2, 12).unwrap();
    let ext_sites: Vec<(&str, u32)> = from_extern
        .references
        .iter()
        .map(|r| (r.module.as_str(), r.start.0))
        .collect();
    assert!(
        ext_sites.contains(&("scripts/door.luau", 2)),
        "{from_extern:#?}"
    );
    assert!(
        ext_sites.contains(&("scripts/door.luau", 6)),
        "{from_extern:#?}"
    );
    assert!(
        ext_sites.contains(&("scripts/lever.luau", 2)),
        "{from_extern:#?}"
    );

    // `open` hook: `e:send("open")` appears strictly in `potential_dynamic`.
    let open = a.references("scripts/door.luau", 9, 15).unwrap();
    assert!(
        open.potential_dynamic
            .iter()
            .any(|r| r.module == "scripts/lever.luau" && r.start.0 == 3),
        "e:send(\"open\") must appear in potential_dynamic: {open:#?}"
    );

    // `close` hook: `self:after(1.0, "close")` appears strictly in `potential_dynamic`.
    let close = a.references("scripts/door.luau", 12, 15).unwrap();
    assert!(
        close
            .potential_dynamic
            .iter()
            .any(|r| r.module == "scripts/door.luau" && r.start.0 == 7),
        "self:after(1.0, \"close\") must appear in potential_dynamic: {close:#?}"
    );

    // Component name `"Door"` in `component("Door", ...)` (line 1, col 25).
    let comp = a.references("scripts/door.luau", 1, 25).unwrap();
    assert_eq!(comp.kind, SymbolKind::Component);
    assert_eq!(comp.symbol, "Door");
    let comp_sites: Vec<(&str, u32)> = comp
        .references
        .iter()
        .map(|r| (r.module.as_str(), r.start.0))
        .collect();
    assert!(comp_sites.contains(&("scripts/door.luau", 1)), "{comp:#?}");
    assert!(comp_sites.contains(&("scripts/lever.luau", 2)), "{comp:#?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn index_unsaved_luaurc_disk_invalidation_broken_siblings_and_cancellation() {
    use std::sync::atomic::AtomicBool;

    let dir = folder("refs-index-lifecycle");
    std::fs::create_dir_all(dir.join("scripts/v1")).unwrap();
    std::fs::create_dir_all(dir.join("scripts/v2")).unwrap();
    std::fs::write(dir.join(".luaurc"), r#"{"aliases":{"Lib":"scripts/v1"}}"#).unwrap();
    std::fs::write(
        dir.join("scripts/v1/api.luau"),
        "--!strict\nlocal A = {}\nfunction A.ping(): number return 1 end\nreturn A\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/v2/api.luau"),
        "--!strict\nlocal B = {}\nfunction B.ping(): number return 2 end\nreturn B\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/app.luau"),
        "--!strict\nlocal Api = require(\"@lib/api\")\nreturn Api.ping()\n",
    )
    .unwrap();
    // Unrelated file with a syntax error must NOT break queries on clean files.
    std::fs::write(dir.join("scripts/broken.luau"), "local x = = =\n").unwrap();

    let mut a = Analysis::new(&dir, Solver::Old).unwrap();
    assert_eq!(
        a.resolve_module("scripts/app.luau", "@lib/api").as_deref(),
        Some("scripts/v1/api.luau")
    );
    let rep1 = a.references("scripts/v1/api.luau", 2, 11).unwrap();
    assert!(
        rep1.references
            .iter()
            .any(|r| r.module == "scripts/app.luau"),
        "{rep1:#?}"
    );

    // Unsaved `.luaurc` override redirects `@lib` to `scripts/v2` without touching disk!
    a.set_source(".luaurc", r#"{"aliases":{"Lib":"scripts/v2"}}"#);
    assert_eq!(
        a.resolve_module("scripts/app.luau", "@lib/api").as_deref(),
        Some("scripts/v2/api.luau")
    );
    let rep2 = a.references("scripts/v2/api.luau", 2, 11).unwrap();
    assert!(
        rep2.references
            .iter()
            .any(|r| r.module == "scripts/app.luau"),
        "unsaved .luaurc must update reverse graph and references: {rep2:#?}"
    );

    // Unsaved `.luau` takes precedence over disk.
    a.set_source(
        "scripts/app.luau",
        "--!strict\nlocal Api = require(\"@lib/api\")\nlocal x = Api.ping()\nreturn Api.ping() + x\n",
    );
    let rep3 = a.references("scripts/v2/api.luau", 2, 11).unwrap();
    let app_hits = rep3
        .references
        .iter()
        .filter(|r| r.module == "scripts/app.luau")
        .count();
    assert_eq!(app_hits, 2, "{rep3:#?}");

    // Disk create + move invalidation.
    std::fs::write(
        dir.join("scripts/extra.luau"),
        "--!strict\nlocal Api = require(\"@lib/api\")\nreturn Api.ping()\n",
    )
    .unwrap();
    a.notify_disk_change("scripts/extra.luau");
    let rep4 = a.references("scripts/v2/api.luau", 2, 11).unwrap();
    assert!(
        rep4.references
            .iter()
            .any(|r| r.module == "scripts/extra.luau"),
        "{rep4:#?}"
    );
    std::fs::rename(
        dir.join("scripts/extra.luau"),
        dir.join("scripts/moved.luau"),
    )
    .unwrap();
    a.notify_disk_move("scripts/extra.luau", "scripts/moved.luau");
    let rep5 = a.references("scripts/v2/api.luau", 2, 11).unwrap();
    assert!(
        rep5.references
            .iter()
            .any(|r| r.module == "scripts/moved.luau")
            && !rep5
                .references
                .iter()
                .any(|r| r.module == "scripts/extra.luau"),
        "{rep5:#?}"
    );

    // Cancellation flag stops query immediately.
    let cancel = AtomicBool::new(true);
    assert!(
        a.references_cancellable("scripts/v2/api.luau", 2, 11, &cancel)
            .is_none()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
fn process_working_set_bytes() -> u64 {
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut std::ffi::c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }
    let mut c = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        page_fault_count: 0,
        peak_working_set_size: 0,
        working_set_size: 0,
        quota_peak_paged_pool_usage: 0,
        quota_paged_pool_usage: 0,
        quota_peak_non_paged_pool_usage: 0,
        quota_non_paged_pool_usage: 0,
        pagefile_usage: 0,
        peak_pagefile_usage: 0,
    };
    // SAFETY: `c` is properly sized with `c.cb` and valid for writes by `K32GetProcessMemoryInfo`.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    if ok != 0 {
        c.working_set_size as u64
    } else {
        0
    }
}

/// Synthetic 200-script and 1,000-script benchmark required by ADR 0128 §6:
/// `cargo test --release -p engine_luau_analysis measure_references_scale -- --ignored --nocapture`
#[test]
#[ignore = "a measurement"]
#[allow(clippy::print_stdout)]
fn measure_references_scale() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    for count in [200usize, 1000usize] {
        let dir = folder(&format!("scale-{count}"));
        std::fs::create_dir_all(dir.join("scripts/lib")).unwrap();
        std::fs::create_dir_all(dir.join("scripts/features")).unwrap();
        std::fs::write(dir.join(".luaurc"), r#"{"aliases":{"Lib":"scripts/lib"}}"#).unwrap();
        std::fs::write(
            dir.join("scripts/lib/core.luau"),
            "--!strict\nexport type Config = { weight: number }\nlocal Core = {}\nfunction Core.compute(x: number, cfg: Config): number\n    return x * cfg.weight\nend\nreturn Core\n",
        )
        .unwrap();
        // 10% of scripts require `@lib/core` directly, 10% transitively via a middle module,
        // and 80% are independent feature scripts with local helpers & same-named unrelated fields.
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

        let ws_before = process_working_set_bytes();
        let t0 = Instant::now();
        let mut a = Analysis::new(&dir, Solver::Old).unwrap();
        let init_t = t0.elapsed();

        // Cold cross-file query on `Core.compute` (line 3, col 14).
        let t_cold = Instant::now();
        let cold = a.references("scripts/lib/core.luau", 3, 14).unwrap();
        let cold_t = t_cold.elapsed();
        let expected_dependents = (count / 10) * 2 + 2; // direct + transitive + core + mid
        assert_eq!(cold.modules_searched, expected_dependents);
        assert!(cold.references.len() >= expected_dependents);

        // Warm cross-file queries (10 iterations -> median & p95).
        let mut warm_cross = Vec::new();
        for _ in 0..10 {
            let t = Instant::now();
            let r = a.references("scripts/lib/core.luau", 3, 14).unwrap();
            warm_cross.push(t.elapsed());
            assert_eq!(r.references.len(), cold.references.len());
        }
        warm_cross.sort();

        // Warm local query (single-module O(1)).
        let mut warm_local = Vec::new();
        for _ in 0..10 {
            let t = Instant::now();
            let r = a.references("scripts/features/m0002.luau", 3, 10).unwrap();
            warm_local.push(t.elapsed());
            assert_eq!(r.modules_searched, 1);
        }
        warm_local.sort();

        // Warm edit + incremental re-query (1 module edited).
        a.set_source(
            "scripts/features/m0000.luau",
            "--!strict\nlocal Core = require(\"@lib/core\")\nlocal function step_0(v: number): number\n    local c: Core.Config = { weight = 3.0 }\n    return Core.compute(v, c) + Core.compute(1, c)\nend\nreturn { step = step_0 }\n",
        );
        let t_edit = Instant::now();
        let after_edit = a.references("scripts/lib/core.luau", 3, 14).unwrap();
        let edit_t = t_edit.elapsed();
        assert_eq!(after_edit.references.len(), cold.references.len() + 1);

        // Cancellation latency: fire cancel 1 ms into a fresh cold cross-file query.
        let mut a_cancel = Analysis::new(&dir, Solver::Old).unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let flag_t = Arc::clone(&flag);
        let cancel_at = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let cancel_at_t = Arc::clone(&cancel_at);
        let handle = std::thread::spawn(move || {
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(1) {
                std::hint::spin_loop();
            }
            *cancel_at_t.lock().unwrap() = Some(Instant::now());
            flag_t.store(true, Ordering::Relaxed);
        });
        let cancelled = a_cancel.references_cancellable("scripts/lib/core.luau", 3, 14, &flag);
        let stop_t = Instant::now();
        handle.join().unwrap();
        let cancel_lag = cancel_at
            .lock()
            .unwrap()
            .map(|t| stop_t.saturating_duration_since(t));

        let ws_after = process_working_set_bytes();
        let ws_delta_mb = ws_after.saturating_sub(ws_before) as f64 / (1024.0 * 1024.0);
        println!(
            "[{count} scripts] init={init_t:?} cold_cross={cold_t:?} (searched={}/{} refs={}) \
             warm_cross_med={:?} warm_cross_p95={:?} warm_local_med={:?} after_1edit={edit_t:?} \
             cancel_returned_none={} cancel_lag={cancel_lag:?} rss_delta={ws_delta_mb:.2} MiB",
            cold.modules_searched,
            count + 2,
            cold.references.len(),
            warm_cross[warm_cross.len() / 2],
            warm_cross[warm_cross.len() - 1],
            warm_local[warm_local.len() / 2],
            cancelled.is_none(),
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
