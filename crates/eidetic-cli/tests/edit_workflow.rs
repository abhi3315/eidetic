//! Real entry points (edit loop and stats): the `eidetic mcp` stdio server
//! (edit_reel, render, library_stats), `eidetic reel edit` and
//! `eidetic stats`.
//!
//! Hermetic by construction: every Eidetic path (database, library, model
//! cache) and HOME point into a per-test temp dir, projects are written by
//! hand, and no op here reaches the embedder — so no personal library is
//! read and no model is downloaded. Render tests need ffmpeg (CI installs
//! it) and skip without it; the media they cut is synthesised by ffmpeg.
//! The exception is the recipe planning test, which imports and embeds a
//! synthetic library: it reads SigLIP base from an existing models cache
//! and skips without one (`EIDETIC_REQUIRE_PLAN=1` makes that a failure).

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// A per-test home under the resolved temp dir. MCP tools refuse to write
/// below a symbolic link, which the temp root itself is on some hosts
/// (macOS's /var), so every test works in real directories.
fn scratch() -> tempfile::TempDir {
    let root = std::fs::canonicalize(std::env::temp_dir()).expect("the temp dir resolves");
    tempfile::tempdir_in(root).expect("create a test home")
}

/// Point every path the binary could touch into `home` — its temp dir
/// included, so tests can see what it leaves behind.
fn hermetic(cmd: &mut Command, home: &Path) {
    let tmp = home.join("tmp");
    std::fs::create_dir_all(&tmp).expect("create the child's TMPDIR");
    let scratch = home.join("eidetic-cache");
    std::fs::create_dir_all(&scratch).expect("create the child's EIDETIC_CACHE_DIR");
    cmd.env("HOME", home)
        .env("TMPDIR", tmp)
        .env("EIDETIC_CACHE_DIR", scratch)
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("EIDETIC_DATABASE_PATH", home.join("eidetic.db"))
        .env("EIDETIC_LIBRARY_DIR", home.join("library"))
        .env("EIDETIC_MODELS_CACHE", home.join("models"))
        .env("EIDETIC_MODEL", "base")
        .env("EIDETIC_LOG", "error");
}

/// A live `eidetic mcp` session speaking newline-delimited JSON-RPC.
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Mcp {
    fn start(home: &Path) -> Mcp {
        Mcp::start_with(home, &[])
    }

    fn start_with(home: &Path, args: &[&str]) -> Mcp {
        Mcp::start_env(home, args, &[])
    }

    fn start_env(home: &Path, args: &[&str], envs: &[(&str, &Path)]) -> Mcp {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
        cmd.arg("mcp").args(args);
        hermetic(&mut cmd, home);
        cmd.envs(envs.iter().copied());
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn eidetic mcp");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut mcp = Mcp {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        mcp.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "edit-workflow-test", "version": "0"},
            }),
        );
        mcp.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        mcp
    }

    fn send(&mut self, msg: &Value) {
        writeln!(self.stdin, "{msg}").expect("write to eidetic mcp");
        self.stdin.flush().expect("flush eidetic mcp stdin");
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            let n = self.stdout.read_line(&mut line).expect("read eidetic mcp");
            assert!(n > 0, "eidetic mcp exited before answering {method}");
            let msg: Value = serde_json::from_str(&line).expect("server speaks JSON");
            if msg["id"] == json!(id) {
                assert!(msg["error"].is_null(), "{method}: {msg}");
                return msg["result"].clone();
            }
        }
    }

    /// Call a tool: Ok(its JSON result) or Err(the error text it reported).
    fn call(&mut self, tool: &str, args: Value) -> Result<Value, String> {
        let result = self.call_raw(tool, args);
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool results are one text block")
            .to_string();
        if result["isError"] == json!(true) {
            Err(text)
        } else {
            Ok(serde_json::from_str(&text).expect("tool results are JSON"))
        }
    }

    /// Call a tool and return the whole `CallToolResult`, every content
    /// block included.
    fn call_raw(&mut self, tool: &str, args: Value) -> Value {
        self.request("tools/call", json!({"name": tool, "arguments": args}))
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct SlotSpec {
    source: PathBuf,
    kind: &'static str,
    start: f64,
    duration: f64,
    transition_in: Value,
}

fn photo(source: &Path, duration: f64) -> SlotSpec {
    SlotSpec {
        source: source.to_path_buf(),
        kind: "photo",
        start: 0.0,
        duration,
        transition_in: json!("cut"),
    }
}

/// Write a project file by hand — what `reel` / `create_reel` would have
/// planned, project id included — and return its path.
fn write_project(dir: &Path, (w, h): (u32, u32), frame: &str, slots: &[SlotSpec]) -> PathBuf {
    let slots: Vec<Value> = slots
        .iter()
        .map(|s| {
            json!({
                "asset": uuid::Uuid::new_v4().to_string(),
                "source": s.source,
                "kind": s.kind,
                "start": s.start,
                "duration": s.duration,
                "score": 0.3,
                "pinned": false,
                "transition_in": s.transition_in,
            })
        })
        .collect();
    let now = chrono::Utc::now();
    let project = json!({
        "version": 1,
        "id": uuid::Uuid::new_v4().to_string(),
        "created": now,
        "modified": now,
        "prompt": "synthetic",
        "width": w,
        "height": h,
        "frame": frame,
        "output": dir.join("reel.mp4"),
        "slots": slots,
    });
    let path = dir.join("reel.eidetic.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&project).unwrap()).unwrap();
    path
}

fn four_photos(dir: &Path) -> PathBuf {
    let slots: Vec<SlotSpec> = (0..4)
        .map(|i| photo(&dir.join(format!("p{i}.png")), 1.0 + i as f64))
        .collect();
    write_project(dir, (320, 180), "auto", &slots)
}

fn saved(project: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(project).unwrap()).unwrap()
}

fn assets(slots: &Value) -> Vec<String> {
    slots
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["asset"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn edit_reel_descriptions_state_the_contract_the_tests_check() {
    let home = scratch();
    let mut mcp = Mcp::start(home.path());
    let tools = mcp.request("tools/list", json!({}));
    let describe = |name: &str| -> String {
        tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("no {name} tool"))["description"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let edit = describe("edit_reel");
    for claim in [
        "BEFORE the call",
        "a drop does not renumber later ops",
        "pin/unpin, retime, transition, swap, rotate, drop, reorder",
        "it applies after swaps",
        "moves with it on reorder",
        "use two calls",
        "changes nothing on disk",
        "add_effect",
        "remove_effect",
        "set_effect_params",
        "At most one effect per slot",
        "refused naming the effect",
        "A query swap ({\"op\":\"swap\",\"slot\":4,\"query\":\"the waterfall\"}) searches within \
         the project's saved scope",
        "\"asset\":\"IMG_2201\",\"start\":12.5",
        "may name a clip outside the scope",
        "naming the latest in-point",
        "candidates listed",
        "start alone",
        "score 0",
        "no op changes the scope",
    ] {
        assert!(edit.contains(claim), "edit_reel description lost {claim:?}");
    }
    let plan = describe("create_reel");
    for claim in [
        "after and before (YYYY-MM-DD, before exclusive) and place",
        "every search the plan makes uses them",
        "saved in the project and returned as scope",
        "refused naming it",
        "Photo times are camera-local and video times UTC",
        "footage received from someone else",
        "origin, exposure",
    ] {
        assert!(
            plan.contains(claim),
            "create_reel description lost {claim:?}"
        );
    }
    assert!(describe("render").contains("reel.mp4 → reel.preview.mp4"));
    assert!(describe("render").contains("hyperframes when the project has effects"));
    assert!(describe("export_otio").contains("effects"));
    // Every tool that writes for a project states the write rule.
    for tool in ["create_reel", "edit_reel", "render", "export_otio"] {
        let d = describe(tool);
        assert!(d.contains("symbolic link"), "{tool}: {d}");
        assert!(d.contains("library directory"), "{tool}: {d}");
    }
    for tool in ["render", "export_otio"] {
        assert!(describe(tool).contains("ops: [] adopts"), "{tool}");
    }
    let create = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "create_reel")
        .unwrap();
    let portrait = create["inputSchema"]["properties"]["portrait"]["description"]
        .as_str()
        .unwrap();
    assert!(portrait.contains("recipe's orientation"), "{portrait}");
}

/// `--size` reads as defaulting to 1920x1080 and a malformed one is refused
/// before any library or model is touched, with or without a recipe.
#[test]
fn reel_help_shows_the_size_default_and_refuses_bad_sizes() {
    let home = scratch();
    let dir = home.path();
    let help = eidetic(dir, &["reel", "--help"]);
    assert!(help.status.success());
    let help = String::from_utf8_lossy(&help.stdout);
    let from = help.find("--size").expect("reel --help lists --size");
    let rest = &help[from + 2..];
    let size = &rest[..rest.find("\n  -").unwrap_or(rest.len())];
    assert!(size.contains("[default: 1920x1080]"), "{size}");

    let recipe = repo_recipe("postcard.json");
    for args in [
        vec!["reel", "a beach", "--size", "0x5", "--dry-run"],
        vec![
            "reel",
            "--recipe",
            recipe.to_str().unwrap(),
            "--size",
            "wide",
            "--dry-run",
        ],
        vec![
            "reel",
            "a beach",
            "--size",
            "wide",
            "--portrait",
            "--dry-run",
        ],
    ] {
        let out = eidetic(dir, &args);
        assert!(!out.status.success(), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("invalid --size"), "{args:?}: {err}");
    }
    assert_no_model_touched(dir);
    assert!(!dir.join("eidetic.db").exists());
}

#[test]
fn edit_reel_applies_batches_against_the_original_numbering_and_persists() {
    let home = scratch();
    let dir = home.path();
    let project = four_photos(dir);
    let a = assets(&saved(&project)["slots"]);
    let mut mcp = Mcp::start(dir);
    let edit = |mcp: &mut Mcp, ops: Value| {
        mcp.call(
            "edit_reel",
            json!({"project": project.to_str().unwrap(), "ops": ops}),
        )
    };

    // A mixed batch, listed out of application order. Every number names
    // the list as it was before the call.
    let out = edit(
        &mut mcp,
        json!([
            {"op": "reorder", "order": [4, 1, 3]},
            {"op": "drop", "slot": 2},
            {"op": "transition", "slot": 1, "style": "crossfade:0.4"},
            {"op": "retime", "slot": 4, "secs": 1.5},
            {"op": "pin", "slot": 3},
        ]),
    )
    .unwrap();
    let slots = &out["slots"];
    assert_eq!(
        assets(slots),
        vec![a[3].clone(), a[0].clone(), a[2].clone()]
    );
    assert_eq!(slots[0]["secs"], json!(1.5));
    assert_eq!(slots[1]["transition_in"], json!("crossfade:0.4"));
    assert_eq!(slots[2]["pinned"], json!(true));
    assert_eq!(slots[0]["n"], json!(1));

    // Persisted: the file on disk is the cut list the tool returned.
    let disk = saved(&project);
    assert_eq!(assets(&disk["slots"]), assets(slots));
    assert_eq!(disk["slots"][2]["pinned"], json!(true));
    assert_eq!(disk["output"], json!(dir.join("reel.mp4")));

    // Refusals change nothing on disk, byte for byte.
    let before = std::fs::read(&project).unwrap();
    for (ops, want) in [
        (json!([{"op": "drop", "slot": 9}]), "no slot 9"),
        (json!([{"op": "drop", "slot": 3}]), "is pinned"),
        (
            json!([{"op": "swap", "slot": 3, "query": "anything"}]),
            "is pinned",
        ),
        // Pins apply first, so pinning in the same call already protects.
        (
            json!([{"op": "drop", "slot": 1}, {"op": "pin", "slot": 1}]),
            "is pinned",
        ),
        // Valid ops before an invalid one do not land either.
        (
            json!([{"op": "retime", "slot": 1, "secs": 4.0}, {"op": "reorder", "order": [1, 2]}]),
            "exactly once",
        ),
    ] {
        let err = edit(&mut mcp, ops.clone()).unwrap_err();
        assert!(err.contains(want), "{ops}: {err}");
        assert_eq!(std::fs::read(&project).unwrap(), before, "{ops} wrote");
    }

    // The documented two-call recipe: reorder, then transition against the
    // numbering the reorder returned.
    let out = edit(&mut mcp, json!([{"op": "reorder", "order": [3, 1, 2]}])).unwrap();
    assert_eq!(
        assets(&out["slots"]),
        vec![a[2].clone(), a[3].clone(), a[0].clone()]
    );
    let out = edit(
        &mut mcp,
        json!([{"op": "transition", "slot": 2, "style": "whip"}]),
    )
    .unwrap();
    assert_eq!(out["slots"][1]["asset"], json!(a[3]));
    assert_eq!(out["slots"][1]["transition_in"], json!("whip:0.2"));
    // Original slot 1's crossfade travelled with its shot to position 3.
    assert_eq!(out["slots"][2]["transition_in"], json!("crossfade:0.4"));
    assert_eq!(
        saved(&project)["slots"][1]["transition_in"]["whip"]["secs"],
        json!(0.2)
    );
}

#[test]
fn reel_edit_cli_shares_the_numbering_and_refuses_without_writing() {
    let home = scratch();
    let dir = home.path();
    let project = four_photos(dir);
    let a = assets(&saved(&project)["slots"]);
    let reel_edit = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
        cmd.args(["reel", "edit"]).arg(&project).args(args);
        hermetic(&mut cmd, dir);
        cmd.output().expect("run eidetic reel edit")
    };

    let before = std::fs::read(&project).unwrap();
    let out = reel_edit(&["--pin", "2", "--drop", "2", "--dry-run"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is pinned"));
    assert_eq!(std::fs::read(&project).unwrap(), before);

    let out = reel_edit(&["--drop", "2", "--reorder", "4,1,3", "--dry-run"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        assets(&saved(&project)["slots"]),
        vec![a[3].clone(), a[0].clone(), a[2].clone()]
    );
    assert!(!dir.join("reel.mp4").exists(), "--dry-run rendered");
}

/// A portrait project whose first slot is a landscape clip with no face
/// data (a strip over its own blur), its second a portrait clip, and its
/// third a portrait-encoded clip turned a quarter: the CLI cut list marks
/// the first and third, and MCP's cut list says `fills_frame` false for
/// them, true for the portrait clip.
#[test]
fn cut_lists_mark_the_slots_that_do_not_fill_the_frame() {
    let home = scratch();
    let dir = home.path();
    let clip = |name: &str| SlotSpec {
        source: dir.join(name),
        kind: "video",
        start: 0.0,
        duration: 2.0,
        transition_in: json!("cut"),
    };
    let project = write_project(
        dir,
        (1080, 1920),
        "auto",
        &[clip("wide.mp4"), clip("tall.mp4"), clip("turned.mp4")],
    );
    let mut p = saved(&project);
    for (i, (w, h)) in [(1920, 1080), (1080, 1920), (1080, 1920)]
        .iter()
        .enumerate()
    {
        p["slots"][i]["geometry"] = json!({
            "width": w, "height": h, "rotation_cw": null, "rotation_applied": true
        });
    }
    p["slots"][2]["rotate"] = json!(270);
    std::fs::write(&project, serde_json::to_vec_pretty(&p).unwrap()).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
    cmd.args(["reel", "edit"])
        .arg(&project)
        .args(["--pin", "2", "--dry-run"]);
    hermetic(&mut cmd, dir);
    let out = cmd.output().expect("run eidetic reel edit");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let marked: Vec<bool> = stdout
        .lines()
        .filter(|l| l.trim_start().starts_with(['1', '2', '3']))
        .map(|l| l.ends_with("[landscape shot letterboxed over a blurred fill]"))
        .collect();
    assert_eq!(marked, vec![true, false, true], "{stdout}");

    let mut mcp = Mcp::start(dir);
    let out = mcp
        .call(
            "edit_reel",
            json!({"project": project.to_str().unwrap(), "ops": [{"op": "unpin", "slot": 2}]}),
        )
        .unwrap();
    let fills: Vec<&Value> = out["slots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["fills_frame"])
        .collect();
    assert_eq!(fills, vec![&json!(false), &json!(true), &json!(false)]);
    assert!(
        out["signals"]
            .as_str()
            .unwrap()
            .contains("fills_frame: false"),
        "{}",
        out["signals"]
    );
}

/// A planned slot's footage source and clipped exposure reach both cut
/// lists: the CLI marks them, MCP returns origin, origin_evidence and
/// exposure, and a slot from before the check has origin null and no
/// exposure key.
#[test]
fn cut_lists_show_each_slots_source_and_clipped_exposure() {
    let home = scratch();
    let dir = home.path();
    let project = four_photos(dir);
    let mut p = saved(&project);
    p["slots"][0]["origin"] = json!({"origin": "received", "evidence": "UUID filename"});
    p["slots"][0]["exposure"] = json!("dark");
    p["slots"][1]["origin"] = json!({"origin": "camera", "evidence": "make Apple"});
    p["slots"][2]["exposure"] = json!("blown");
    std::fs::write(&project, serde_json::to_vec_pretty(&p).unwrap()).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
    cmd.args(["reel", "edit"])
        .arg(&project)
        .args(["--pin", "4", "--dry-run"]);
    hermetic(&mut cmd, dir);
    let out = cmd.output().expect("run eidetic reel edit");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("[received: UUID filename] [frame mostly near black]"),
        "{stdout}"
    );
    assert!(stdout.contains("[camera: make Apple]"), "{stdout}");
    assert!(stdout.contains("[frame blown out]"), "{stdout}");

    let mut mcp = Mcp::start(dir);
    let out = mcp
        .call(
            "edit_reel",
            json!({"project": project.to_str().unwrap(), "ops": [{"op": "unpin", "slot": 4}]}),
        )
        .unwrap();
    let slots = &out["slots"];
    assert_eq!(slots[0]["origin"], json!("received"));
    assert_eq!(slots[0]["origin_evidence"], json!("UUID filename"));
    assert_eq!(slots[0]["exposure"], json!("dark"));
    assert_eq!(slots[1]["origin"], json!("camera"));
    assert!(slots[1].get("exposure").is_none(), "{}", slots[1]);
    assert_eq!(slots[2]["exposure"], json!("blown"));
    assert_eq!(slots[3]["origin"], Value::Null);
    assert_eq!(slots[3]["origin_evidence"], Value::Null);
    let note = out["signals"].as_str().unwrap();
    for claim in [
        "origin: the footage source",
        "exposure: dark",
        "Swaps and voiceover",
    ] {
        assert!(note.contains(claim), "signals note lost {claim:?}: {note}");
    }
    // Kept in the file as planned.
    assert_eq!(saved(&project)["slots"][0]["exposure"], json!("dark"));
}

#[test]
fn reel_edit_cli_repairs_a_project_the_mcp_tools_refuse() {
    let home = scratch();
    let dir = home.path();
    let project = four_photos(dir);
    let mut broken = saved(&project);
    broken["slots"][0]["duration"] = json!(-1.0);
    std::fs::write(&project, serde_json::to_vec_pretty(&broken).unwrap()).unwrap();
    let arg = project.to_str().unwrap();
    let mut mcp = Mcp::start(dir);

    let err = mcp
        .call("export_otio", json!({"project": arg}))
        .unwrap_err();
    assert!(err.contains("unusable duration (-1)"), "{err}");
    assert!(err.contains("eidetic reel edit"), "{err}");

    // The CLI reads the operator's own file without range checks, so the
    // route the refusal names can retime the bad slot.
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
    cmd.args(["reel", "edit"])
        .arg(&project)
        .args(["--retime", "1", "2", "--dry-run"]);
    hermetic(&mut cmd, dir);
    let out = cmd.output().expect("run eidetic reel edit");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(saved(&project)["slots"][0]["duration"], json!(2.0));

    mcp.call("export_otio", json!({"project": arg})).unwrap();
    assert!(dir.join("reel.otio").is_file());
}

// ---------------------------------------------------------------------------
// Effects (add_effect / set_effect_params / remove_effect, list_effects)
// ---------------------------------------------------------------------------

#[test]
fn list_effects_offers_title_with_its_params_schema() {
    let home = scratch();
    let mut mcp = Mcp::start(home.path());
    let out = mcp.call("list_effects", json!({})).unwrap();
    let title = out["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == "title")
        .unwrap_or_else(|| panic!("no title in {out}"))
        .clone();
    assert_eq!(title["version"], 1);
    assert_eq!(title["kind"], "overlay");
    assert!(title["summary"].as_str().unwrap().len() > 20, "{title}");
    assert_eq!(title["slots"]["min"], 1);
    assert_eq!(title["total_secs"]["min"], 1.5);
    let schema = &title["params_schema"];
    assert!(schema["properties"]["text"].is_object(), "{schema}");
    assert_eq!(schema["additionalProperties"], json!(false), "{schema}");
    assert!(
        out["note"]
            .as_str()
            .unwrap()
            .contains("eidetic engine install")
    );
}

#[test]
fn list_effects_offers_shape_split_as_a_covering_effect() {
    let home = scratch();
    let mut mcp = Mcp::start(home.path());
    let out = mcp.call("list_effects", json!({})).unwrap();
    let split = out["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == "shape-split")
        .unwrap_or_else(|| panic!("no shape-split in {out}"))
        .clone();
    assert_eq!(split["version"], 1);
    assert_eq!(split["kind"], "covering");
    assert_eq!(
        (split["slots"]["min"].clone(), split["slots"]["max"].clone()),
        (json!(3), json!(10))
    );
    assert_eq!(
        (
            split["slot_secs"]["min"].clone(),
            split["slot_secs"]["max"].clone()
        ),
        (json!(0.25), json!(3.0))
    );
    assert_eq!(split["total_secs"]["max"], 10.0);
    let schema = &split["params_schema"];
    for field in ["shapes", "stroke", "stroke_colour"] {
        assert!(schema["properties"][field].is_object(), "{field}: {schema}");
    }
    assert_eq!(schema["additionalProperties"], json!(false), "{schema}");
    assert!(
        out["note"].as_str().unwrap().contains("cut transition"),
        "{out}"
    );
}

#[test]
fn list_effects_offers_text_behind_subject() {
    let home = scratch();
    let mut mcp = Mcp::start(home.path());
    let out = mcp.call("list_effects", json!({})).unwrap();
    let behind = out["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == "text-behind-subject")
        .unwrap_or_else(|| panic!("no text-behind-subject in {out}"))
        .clone();
    assert_eq!(behind["version"], 1);
    assert_eq!(behind["kind"], "overlay");
    assert_eq!(
        (
            behind["slots"]["min"].clone(),
            behind["slots"]["max"].clone()
        ),
        (json!(1), json!(1))
    );
    assert_eq!(
        (
            behind["slot_secs"]["min"].clone(),
            behind["slot_secs"]["max"].clone()
        ),
        (json!(1.5), json!(6.0))
    );
    let schema = &behind["params_schema"];
    for field in ["text", "kicker", "colour"] {
        assert!(schema["properties"][field].is_object(), "{field}: {schema}");
    }
    assert_eq!(schema["required"], json!(["text"]), "{schema}");
    assert_eq!(schema["additionalProperties"], json!(false), "{schema}");
    let note = out["note"].as_str().unwrap();
    assert!(note.contains("cover-framed slot"), "{note}");
}

/// add_effect text-behind-subject refusals over MCP: each names the field
/// or the limit, the project file stays byte for byte as it was, and no
/// model is loaded (the framing and params are refused before any
/// footage is sampled).
#[test]
fn edit_reel_refuses_a_text_behind_subject_it_cannot_place() {
    let home = scratch();
    let dir = home.path();
    let clip = dir.join("clip.mp4");
    let slots: Vec<SlotSpec> = [2.0, 1.0, 3.0]
        .iter()
        .map(|&secs| clip_slot(&clip, secs, json!("cut")))
        .collect();
    // Landscape and auto: video slots are padded.
    let project = write_project(dir, (1920, 1080), "auto", &slots);
    let mut mcp = Mcp::start(dir);
    let before = std::fs::read(&project).unwrap();
    let add = |first: usize, last: usize, params: Value| {
        json!([{"op": "add_effect", "effect": "text-behind-subject", "first": first,
                "last": last, "params": params}])
    };
    for (ops, want) in [
        (
            add(1, 1, json!({"text": "Ladakh"})),
            "slot 1 is framed pad (--frame pad, or auto on a landscape reel, which pads); plan \
             with --frame cover",
        ),
        (
            add(1, 3, json!({"text": "Ladakh"})),
            "covers 3 slots (1-3); a text-behind-subject covers 1 to 1",
        ),
        (
            add(2, 2, json!({"text": "Ladakh"})),
            "slot 2 runs 1.00 s; a text-behind-subject's slots run 1.5 to 6 s",
        ),
        (add(3, 3, json!({"text": ""})), "text is empty"),
        (
            add(3, 3, json!({"text": "ABCDEFGHIJKLMNOPQ"})),
            "text is 17 characters; at most 16",
        ),
        (
            add(3, 3, json!({"text": "x", "font": "Inter"})),
            "unknown field `font`",
        ),
    ] {
        let err = mcp
            .call(
                "edit_reel",
                json!({"project": project.to_str().unwrap(), "ops": ops}),
            )
            .unwrap_err();
        assert!(err.contains(want), "{ops}: {err}");
        assert_eq!(std::fs::read(&project).unwrap(), before, "{ops} wrote");
    }
    assert_no_model_touched(dir);
}

#[test]
fn list_effects_offers_subject_pop() {
    let home = scratch();
    let mut mcp = Mcp::start(home.path());
    let out = mcp.call("list_effects", json!({})).unwrap();
    let pop = out["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == "subject-pop")
        .unwrap_or_else(|| panic!("no subject-pop in {out}"))
        .clone();
    assert_eq!(pop["version"], 1);
    assert_eq!(pop["kind"], "overlay");
    assert_eq!(
        (pop["slots"]["min"].clone(), pop["slots"]["max"].clone()),
        (json!(1), json!(1))
    );
    assert_eq!(
        (
            pop["slot_secs"]["min"].clone(),
            pop["slot_secs"]["max"].clone()
        ),
        (json!(1.0), json!(8.0))
    );
    let schema = &pop["params_schema"];
    for field in ["background", "amount"] {
        assert!(schema["properties"][field].is_object(), "{field}: {schema}");
    }
    assert_eq!(schema["additionalProperties"], json!(false), "{schema}");
    let note = out["note"].as_str().unwrap();
    assert!(note.contains("subject-pop"), "{note}");
}

#[test]
fn list_effects_offers_punch_in() {
    let home = scratch();
    let mut mcp = Mcp::start(home.path());
    let out = mcp.call("list_effects", json!({})).unwrap();
    let punch = out["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == "punch-in")
        .unwrap_or_else(|| panic!("no punch-in in {out}"))
        .clone();
    assert_eq!(punch["version"], 1);
    assert_eq!(punch["kind"], "overlay");
    assert_eq!(
        (punch["slots"]["min"].clone(), punch["slots"]["max"].clone()),
        (json!(1), json!(16))
    );
    assert_eq!(punch["total_secs"]["max"], json!(30.0));
    let schema = &punch["params_schema"];
    for field in ["style", "scale", "every"] {
        assert!(schema["properties"][field].is_object(), "{field}: {schema}");
    }
    assert_eq!(schema["properties"]["every"]["enum"], json!([1, 2, 4]));
    assert_eq!(schema["additionalProperties"], json!(false), "{schema}");
    assert!(
        punch["summary"].as_str().unwrap().contains("beat grid"),
        "{punch}"
    );
    let note = out["note"].as_str().unwrap();
    assert!(note.contains("punch-in"), "{note}");
}

/// add_effect subject-pop refusals over MCP: each names the field or the
/// limit, the project file stays byte for byte as it was, and no model is
/// loaded (the framing and params are refused before any footage is
/// sampled).
#[test]
fn edit_reel_refuses_a_subject_pop_it_cannot_place() {
    let home = scratch();
    let dir = home.path();
    let clip = dir.join("clip.mp4");
    let slots: Vec<SlotSpec> = [2.0, 0.5, 3.0]
        .iter()
        .map(|&secs| clip_slot(&clip, secs, json!("cut")))
        .collect();
    // Landscape and auto: video slots are padded.
    let project = write_project(dir, (1920, 1080), "auto", &slots);
    let mut mcp = Mcp::start(dir);
    let before = std::fs::read(&project).unwrap();
    let add = |first: usize, last: usize, params: Value| {
        json!([{"op": "add_effect", "effect": "subject-pop", "first": first,
                "last": last, "params": params}])
    };
    for (ops, want) in [
        (
            add(1, 1, json!({})),
            "effect 1 (subject-pop over slots 1-1): it needs a cover-framed slot, and slot 1 is \
             framed pad",
        ),
        (
            add(1, 2, json!({})),
            "covers 2 slots (1-2); a subject-pop covers 1 to 1",
        ),
        (
            add(2, 2, json!({})),
            "slot 2 runs 0.50 s; a subject-pop's slots run 1 to 8 s",
        ),
        (
            add(3, 3, json!({"amount": 2})),
            "amount 2 is outside 0 to 1",
        ),
        (add(3, 3, json!({"halo": 1})), "unknown field `halo`"),
        (
            add(3, 3, json!({"background": "sepia"})),
            "background: unknown variant `sepia`",
        ),
    ] {
        let err = mcp
            .call(
                "edit_reel",
                json!({"project": project.to_str().unwrap(), "ops": ops}),
            )
            .unwrap_err();
        assert!(err.contains(want), "{ops}: {err}");
        assert_eq!(std::fs::read(&project).unwrap(), before, "{ops} wrote");
    }
    assert_no_model_touched(dir);
}

#[test]
fn list_effects_offers_freeze_title() {
    let home = scratch();
    let mut mcp = Mcp::start(home.path());
    let out = mcp.call("list_effects", json!({})).unwrap();
    let freeze = out["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == "freeze-title")
        .unwrap_or_else(|| panic!("no freeze-title in {out}"))
        .clone();
    assert_eq!(freeze["version"], 1);
    assert_eq!(freeze["kind"], "overlay");
    assert_eq!(
        (
            freeze["slots"]["min"].clone(),
            freeze["slots"]["max"].clone()
        ),
        (json!(1), json!(1))
    );
    let schema = &freeze["params_schema"];
    for field in ["text", "subtitle", "colour", "accent", "hold"] {
        assert!(schema["properties"][field].is_object(), "{field}: {schema}");
    }
    assert_eq!(schema["additionalProperties"], json!(false), "{schema}");
    assert!(
        freeze["summary"].as_str().unwrap().contains("last slot"),
        "{freeze}"
    );
    let note = out["note"].as_str().unwrap();
    assert!(
        note.contains("A freeze-title goes on the reel's LAST slot"),
        "{note}"
    );
}

/// Three cover-framed photo slots, the last 2 s long.
fn three_photos(dir: &Path) -> PathBuf {
    let slots: Vec<SlotSpec> = [1.0, 1.0, 2.0]
        .iter()
        .enumerate()
        .map(|(i, &secs)| photo(&dir.join(format!("p{i}.png")), secs))
        .collect();
    write_project(dir, (180, 320), "cover", &slots)
}

/// add_effect freeze-title refusals over MCP, and edits that would move one
/// off the end: each names the rule and the numbers, the project file stays
/// byte for byte as it was, and no model is loaded (they are refused before
/// any footage is sampled).
#[test]
fn edit_reel_refuses_a_freeze_title_that_does_not_end_the_reel() {
    let home = scratch();
    let dir = home.path();
    let project = three_photos(dir);
    let mut mcp = Mcp::start(dir);
    let before = std::fs::read(&project).unwrap();
    let add = |first: usize, last: usize, params: Value| {
        json!([{"op": "add_effect", "effect": "freeze-title", "first": first,
                "last": last, "params": params}])
    };
    let refused = |mcp: &mut Mcp, ops: &Value, want: &str| {
        let err = mcp
            .call(
                "edit_reel",
                json!({"project": project.to_str().unwrap(), "ops": ops}),
            )
            .unwrap_err();
        assert!(err.contains(want), "{ops}: {err}");
    };
    for (ops, want) in [
        (
            add(2, 2, json!({"text": "Goa"})),
            "effect 1 (freeze-title): slot 2 is not the reel's last (3 slots); a freeze-title \
             ends the reel: put it on slot 3 or drop the slots after it",
        ),
        (
            add(2, 3, json!({"text": "Goa"})),
            "covers 2 slots (2-3); a freeze-title covers 1 to 1",
        ),
        (
            add(3, 3, json!({"text": "Goa", "hold": 3})),
            "a hold of 3.00 s does not fit slot 3, which shows 2.00 s",
        ),
        (
            add(3, 3, json!({"text": "x".repeat(25)})),
            "text is 25 characters; at most 24",
        ),
        (
            add(3, 3, json!({"text": "Goa", "kicker": "x"})),
            "unknown field `kicker`",
        ),
    ] {
        refused(&mut mcp, &ops, want);
        assert_eq!(std::fs::read(&project).unwrap(), before, "{ops} wrote");
    }

    // A project that already ends on one.
    let mut v = saved(&project);
    v["version"] = json!(8);
    v["effects"] = json!([{"effect": "freeze-title", "version": 1, "first": 3, "last": 3,
                           "params": {"text": "Goa"}}]);
    std::fs::write(&project, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    let before = std::fs::read(&project).unwrap();
    for (ops, want) in [
        (
            json!([{"op": "reorder", "order": [3, 1, 2]}]),
            "slot 1 is not the reel's last (3 slots)",
        ),
        (
            json!([{"op": "transition", "slot": 3, "style": "crossfade:1"}]),
            "a hold of 1.50 s does not fit slot 3, which shows 1.00 s after the 1.00 s \
             transition into it",
        ),
    ] {
        refused(&mut mcp, &ops, want);
        assert_eq!(std::fs::read(&project).unwrap(), before, "{ops} wrote");
    }
    // The ffmpeg engine draws no effects.
    let err = mcp
        .call(
            "render",
            json!({"project": project.to_str().unwrap(), "engine": "ffmpeg"}),
        )
        .unwrap_err();
    assert!(
        err.contains("effect 1 (freeze-title over slots 3-3)"),
        "{err}"
    );
    assert_eq!(std::fs::read(&project).unwrap(), before);

    // A flash into it is a cut: accepted and saved with its numbers.
    let out = mcp
        .call(
            "edit_reel",
            json!({"project": project.to_str().unwrap(),
                   "ops": [{"op": "transition", "slot": 3, "style": "flash:0.25:0.8"}]}),
        )
        .unwrap();
    assert_eq!(out["slots"][2]["transition_in"], "flash:0.25:0.8", "{out}");
    let v = saved(&project);
    assert_eq!(v["version"], 8);
    assert_eq!(
        v["slots"][2]["transition_in"],
        json!({"flash": {"strength": 0.8, "fade": 0.25}})
    );
    // Dropping a slot before it keeps it last.
    mcp.call(
        "edit_reel",
        json!({"project": project.to_str().unwrap(), "ops": [{"op": "drop", "slot": 1}]}),
    )
    .unwrap();
    assert_eq!(saved(&project)["effects"][0]["first"], 2);
    assert_no_model_touched(dir);
}

#[test]
fn edit_reel_adds_a_shape_split_and_keeps_its_inner_joints_cuts() {
    let home = scratch();
    let dir = home.path();
    let slots: Vec<SlotSpec> = (0..6)
        .map(|i| photo(&dir.join(format!("p{i}.png")), 1.0))
        .collect();
    let project = write_project(dir, (320, 180), "auto", &slots);
    let mut mcp = Mcp::start(dir);
    let edit = |mcp: &mut Mcp, ops: Value| {
        mcp.call(
            "edit_reel",
            json!({"project": project.to_str().unwrap(), "ops": ops}),
        )
    };
    // A crossfade inside the range is refused with the effect, naming the
    // slot, and nothing is written.
    let before = std::fs::read(&project).unwrap();
    let err = edit(
        &mut mcp,
        json!([
            {"op": "transition", "slot": 4, "style": "crossfade:0.4"},
            {"op": "add_effect", "effect": "shape-split", "first": 2, "last": 6, "params": {}},
        ]),
    )
    .unwrap_err();
    assert!(
        err.contains(
            "effect 1 (shape-split): slot 4 joins slot 3 with a transition that is not a cut"
        ),
        "{err}"
    );
    assert_eq!(std::fs::read(&project).unwrap(), before);

    let out = edit(
        &mut mcp,
        json!([{"op": "add_effect", "effect": "shape-split", "first": 2, "last": 6,
                "params": {"shapes": ["wedge", "slice", "slice", "iris"]}, "seed": 3}]),
    )
    .unwrap();
    assert_eq!(out["effects"][0]["effect"], "shape-split");
    let disk = saved(&project);
    assert_eq!(disk["version"], 4);
    assert_eq!(disk["effects"][0]["params"]["shapes"][3], "iris");

    // A later transition inside the range is refused too.
    let before = std::fs::read(&project).unwrap();
    let err = edit(
        &mut mcp,
        json!([{"op": "transition", "slot": 5, "style": "dip"}]),
    )
    .unwrap_err();
    assert!(err.contains("slot 5 joins slot 4"), "{err}");
    assert_eq!(std::fs::read(&project).unwrap(), before);
}

#[test]
fn edit_reel_adds_reparams_and_removes_effects_that_follow_the_cut() {
    let home = scratch();
    let dir = home.path();
    // Slots of 1, 2, 3 and 4 s.
    let project = four_photos(dir);
    let mut mcp = Mcp::start(dir);
    let edit = |mcp: &mut Mcp, ops: Value| {
        mcp.call(
            "edit_reel",
            json!({"project": project.to_str().unwrap(), "ops": ops}),
        )
    };

    let out = edit(
        &mut mcp,
        json!([{"op": "add_effect", "effect": "title", "first": 2, "last": 3,
                "params": {"text": "Kashmir", "subtitle": "2026"}}]),
    )
    .unwrap();
    let fx = &out["effects"][0];
    assert_eq!(
        (fx["n"].clone(), fx["effect"].clone()),
        (json!(1), json!("title"))
    );
    assert_eq!(
        (fx["first"].clone(), fx["last"].clone()),
        (json!(2), json!(3))
    );
    assert_eq!(
        (fx["start"].clone(), fx["end"].clone()),
        (json!(1.0), json!(6.0))
    );
    assert_eq!(fx["params"]["subtitle"], "2026");
    let disk = saved(&project);
    assert_eq!(disk["version"], 3);
    assert_eq!(disk["effects"][0]["params"]["text"], "Kashmir");

    let out = edit(
        &mut mcp,
        json!([{"op": "set_effect_params", "effect": 1,
                "params": {"text": "Ladakh", "position": "top"}}]),
    )
    .unwrap();
    assert_eq!(out["effects"][0]["params"]["text"], "Ladakh");
    assert_eq!(saved(&project)["version"], 3);
    assert!(out.get("notes").is_none(), "{out}");

    // Refusals name the effect and change nothing on disk.
    let before = std::fs::read(&project).unwrap();
    for (ops, want) in [
        (
            json!([{"op": "reorder", "order": [2, 1, 3, 4]}]),
            "would split effect 1 (title over slots 2-3)",
        ),
        (
            json!([{"op": "add_effect", "effect": "title", "first": 3, "last": 4,
                    "params": {"text": "x"}}]),
            "both cover slot 3",
        ),
        (
            json!([{"op": "set_effect_params", "effect": 1, "params": {"text": "x", "size": 9}}]),
            "unknown field `size`",
        ),
        (json!([{"op": "remove_effect", "effect": 2}]), "no effect 2"),
    ] {
        let err = edit(&mut mcp, ops.clone()).unwrap_err();
        assert!(err.contains(want), "{ops}: {err}");
        assert_eq!(std::fs::read(&project).unwrap(), before, "{ops} wrote");
    }

    // Swap-free edits keep it on its slots; moving the whole range moves it.
    let out = edit(
        &mut mcp,
        json!([{"op": "retime", "slot": 2, "secs": 2.5}, {"op": "reorder", "order": [2, 3, 1, 4]}]),
    )
    .unwrap();
    assert_eq!(
        (
            out["effects"][0]["first"].clone(),
            out["effects"][0]["last"].clone()
        ),
        (json!(1), json!(2))
    );
    assert_eq!(out["effects"][0]["end"], json!(5.5));

    // A drop inside the range shrinks it, and the result says so.
    let out = edit(&mut mcp, json!([{"op": "drop", "slot": 1}])).unwrap();
    assert_eq!(
        (
            out["effects"][0]["first"].clone(),
            out["effects"][0]["last"].clone()
        ),
        (json!(1), json!(1))
    );
    let notes = out["notes"].to_string();
    assert!(notes.contains("now covers slots 1-1"), "{notes}");

    let out = edit(&mut mcp, json!([{"op": "remove_effect", "effect": 1}])).unwrap();
    assert_eq!(out["effects"], json!([]));
    let disk = saved(&project);
    assert_eq!(
        disk["version"], 1,
        "a project without effects saves as before"
    );
    assert!(disk.get("effects").is_none());
}

#[test]
fn reel_edit_cli_adds_reparams_and_removes_effects() {
    let home = scratch();
    let dir = home.path();
    let project = four_photos(dir);
    let reel_edit = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
        cmd.args(["reel", "edit"])
            .arg(&project)
            .args(args)
            .arg("--dry-run");
        hermetic(&mut cmd, dir);
        cmd.output().expect("run eidetic reel edit")
    };
    let ok = |out: &std::process::Output| {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let stdout = ok(&reel_edit(&[
        "--add-effect",
        "title",
        "2",
        "3",
        r#"{"text":"Kashmir"}"#,
        "--effect-seed",
        "7",
    ]));
    assert!(stdout.contains("Effects:"), "{stdout}");
    assert!(
        stdout.contains(r#"title over slots 2-3 (1.0–6.0s): "Kashmir""#),
        "{stdout}"
    );
    let disk = saved(&project);
    assert_eq!(disk["version"], 3);
    assert_eq!(disk["effects"][0]["seed"], 7);

    ok(&reel_edit(&[
        "--set-effect-params",
        "1",
        r#"{"text":"Ladakh"}"#,
    ]));
    assert_eq!(saved(&project)["effects"][0]["params"]["text"], "Ladakh");

    // Dropping every slot of the range removes the effect and says so.
    let out = reel_edit(&["--drop", "2", "--drop", "3"]);
    ok(&out);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("covered only dropped slots and was removed"),
        "{stderr}"
    );
    assert_eq!(saved(&project)["version"], 1);

    ok(&reel_edit(&[
        "--add-effect",
        "title",
        "1",
        "2",
        r#"{"text":"Again"}"#,
    ]));
    ok(&reel_edit(&["--remove-effect", "1"]));
    assert!(saved(&project).get("effects").is_none());

    let before = std::fs::read(&project).unwrap();
    for (args, want) in [
        (
            vec!["--add-effect", "sparkle", "1", "1", "{}"],
            "valid: title",
        ),
        (
            vec!["--add-effect", "title", "1", "1", "[1]"],
            "--add-effect expects its params as a JSON object",
        ),
        (vec!["--set-effect-params", "1", "{}"], "no effect 1"),
        (vec!["--remove-effect", "1"], "no effect 1"),
    ] {
        let out = reel_edit(&args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}");
        assert!(stderr.contains(want), "{args:?}: {stderr}");
        assert_eq!(std::fs::read(&project).unwrap(), before, "{args:?} wrote");
    }
}

/// Four photo slots of 1 s with a title over slots 2-3, saved as the
/// edit tools would save it.
fn titled_project(dir: &Path) -> PathBuf {
    let slots: Vec<SlotSpec> = (0..4)
        .map(|i| photo(&dir.join(format!("p{i}.png")), 1.0))
        .collect();
    let project = write_project(dir, (160, 90), "auto", &slots);
    let mut v = saved(&project);
    v["version"] = json!(3);
    v["effects"] = json!([{"effect": "title", "version": 1, "first": 2, "last": 3,
                           "params": {"text": "Kashmir"}}]);
    std::fs::write(&project, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    project
}

#[test]
fn a_project_with_effects_refuses_the_ffmpeg_engine_and_needs_the_install() {
    let home = scratch();
    let dir = home.path();
    let project = titled_project(dir);
    let p = project.to_str().unwrap();
    let output = dir.join("reel.mp4");
    let before = bytes(&project);

    // The CLI: ffmpeg is refused naming the effect; auto picks the effects
    // engine, which is not installed. Neither saves the edit.
    for (engine, want) in [
        ("ffmpeg", "effect 1 (title over slots 2-3)"),
        ("auto", "is not installed"),
    ] {
        let out = eidetic(
            dir,
            &["reel", "edit", p, "--engine", engine, "--look", "mono"],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{engine}");
        assert!(stderr.contains(want), "{engine}: {stderr}");
        assert!(
            stderr.contains("eidetic engine install"),
            "{engine}: {stderr}"
        );
        if engine == "auto" {
            assert!(
                !stderr.contains("only the effects engine draws"),
                "{stderr}"
            );
        }
        assert_eq!(bytes(&project), before, "{engine}: the edit was saved");
    }

    // MCP render: the same refusals, before anything is written.
    let mut mcp = Mcp::start(dir);
    for engine in [Some("ffmpeg"), Some("auto"), None] {
        let mut args = json!({"project": p});
        if let Some(e) = engine {
            args["engine"] = json!(e);
        }
        let err = mcp.call("render", args).unwrap_err();
        assert!(err.contains("eidetic engine install"), "{engine:?}: {err}");
        if engine == Some("ffmpeg") {
            assert!(err.contains("title"), "{err}");
        } else {
            // auto picks the effects engine rather than refusing as ffmpeg.
            assert!(err.contains("is not installed"), "{engine:?}: {err}");
            assert!(
                !err.contains("only the effects engine draws"),
                "{engine:?}: {err}"
            );
        }
    }
    assert!(!output.exists());
    assert_eq!(render_dir_listing(dir), Vec::<String>::new());
    assert_eq!(render_litter(dir), Vec::<String>::new());
    assert_eq!(bytes(&project), before);

    // The engine is chosen for the project as edited. Removing the effect
    // gets past the ffmpeg refusal in the same call and saves the edit
    // (the render itself may then fail: the photos do not exist)...
    let out = eidetic(
        dir,
        &[
            "reel",
            "edit",
            p,
            "--remove-effect",
            "1",
            "--engine",
            "ffmpeg",
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("only the effects engine draws"),
        "{stderr}"
    );
    assert!(saved(&project).get("effects").is_none(), "{stderr}");
    // ...and adding one to a project without effects is refused before
    // anything is saved.
    let bare = bytes(&project);
    let out = eidetic(
        dir,
        &[
            "reel",
            "edit",
            p,
            "--add-effect",
            "title",
            "2",
            "3",
            r#"{"text":"Kashmir"}"#,
            "--engine",
            "ffmpeg",
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("effect 1 (title over slots 2-3)"),
        "{stderr}"
    );
    assert_eq!(bytes(&project), bare, "the added effect was saved");
}

// ---------------------------------------------------------------------------
// Stats readiness
// ---------------------------------------------------------------------------

/// The id `EIDETIC_MODEL=base` resolves to (ADR-0013 pins the revision).
const PINNED_BASE: &str = "siglip2-base-patch16-256@d1114256522a37ffa257a0a58017348ab0058db2";
/// The same variant as migration 009 recorded it, before the pin.
const LEGACY_BASE: &str = "siglip2-base-patch16-256";

/// Seed `home`'s database: a photo embedded under the legacy id, one under
/// the pinned id, and a video with no frames at all.
fn seed_mixed_library(home: &Path) {
    let config = eidetic_core::Config {
        database_path: home.join("eidetic.db"),
        paths: eidetic_core::Paths {
            library_dir: home.join("library"),
            models_cache: home.join("models"),
            cache_dir: home.join("eidetic-cache"),
        },
    };
    let asset = |byte: char, name: &str, mime: &str| eidetic_db::NewAsset {
        hash: byte.to_string().repeat(64),
        original_filename: name.to_string(),
        storage_path: home.join("library").join(name),
        file_size: 1,
        mime_type: Some(mime.to_string()),
        date_taken: None,
        latitude: None,
        longitude: None,
        camera_make: None,
        camera_model: None,
        lens_make: None,
        lens_model: None,
        focal_length: None,
        focal_length_35mm: None,
        aperture: None,
        shutter: None,
        iso: None,
        orientation: None,
        altitude: None,
        gps_direction: None,
        exif_raw: None,
        country_code: None,
        country_name: None,
        admin1: None,
        place: None,
        place_distance_m: None,
        thumbnails_generated: true,
        duration_secs: None,
        video_codec: None,
        pixel_width: None,
        pixel_height: None,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let pool = eidetic_db::connect(&config).await.unwrap();
        let repo = eidetic_db::AssetsRepo::new(pool.clone());
        let insert = |a| async {
            match repo.insert_asset(a).await.unwrap() {
                eidetic_db::InsertOutcome::Inserted(id) => id,
                eidetic_db::InsertOutcome::Existing(_) => panic!("fixture hashes are unique"),
            }
        };
        let legacy = insert(asset('a', "legacy.jpg", "image/jpeg")).await;
        let pinned = insert(asset('b', "pinned.jpg", "image/jpeg")).await;
        insert(asset('c', "clip.mp4", "video/mp4")).await;
        let v = vec![0.0f32; 768];
        repo.store_embedding(legacy, &v, LEGACY_BASE).await.unwrap();
        repo.store_embedding(pinned, &v, PINNED_BASE).await.unwrap();
        pool.close().await;
    });
}

/// `SiglipEmbedder::load` creates the models dir before it downloads
/// anything, so its absence proves no load was attempted.
fn assert_no_model_touched(home: &Path) {
    assert!(!home.join("models").exists(), "a model load was attempted");
    assert!(
        !home.join("cache").join("huggingface").exists(),
        "something reached the HuggingFace cache"
    );
}

#[test]
fn stats_cli_reports_readiness_for_the_active_model_without_loading_it() {
    let home = scratch();
    seed_mixed_library(home.path());

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
    cmd.arg("stats");
    hermetic(&mut cmd, home.path());
    let out = cmd.output().expect("run eidetic stats");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let line = |label: &str| -> String {
        stdout
            .lines()
            .find(|l| l.trim_start().starts_with(label))
            .unwrap_or_else(|| panic!("no {label:?} line in:\n{stdout}"))
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    assert_eq!(
        line("Stored"),
        "Stored 2 (assets with an embedding from any model)"
    );
    assert_eq!(line("Model"), format!("Model {PINNED_BASE}"));
    assert_eq!(line("ready"), "ready 1");
    assert_eq!(line("pending"), "pending 1 images, 1 videos");
    assert!(stdout.contains("run `eidetic embed`"), "{stdout}");
    assert_no_model_touched(home.path());
}

#[test]
fn library_stats_reports_readiness_for_the_active_model_without_loading_it() {
    let home = scratch();
    seed_mixed_library(home.path());

    let mut mcp = Mcp::start(home.path());
    let s = mcp.call("library_stats", json!({})).unwrap();
    assert_eq!(s["assets"], json!(3));
    assert_eq!(s["embedded"], json!(2), "stored vectors from any model");
    assert_eq!(s["model"], json!(PINNED_BASE));
    assert_eq!(s["ready"], json!(1));
    assert_eq!(s["pending"], json!({"images": 1, "videos": 1}));
    assert!(s.get("needs_embed").is_none(), "{s}");
    drop(mcp);
    assert_no_model_touched(home.path());
}

// ---------------------------------------------------------------------------
// Rendering (needs ffmpeg)
// ---------------------------------------------------------------------------

fn ffmpeg(args: &[&str]) {
    let ffmpeg = eidetic_ingest::video::ffmpeg().expect("caller checked for ffmpeg");
    let output = Path::new(args.last().expect("ffmpeg args end with the output"));
    eidetic_ingest::subprocess::run(
        Command::new(ffmpeg).args(["-y", "-v", "error"]).args(args),
        output,
        std::time::Duration::from_secs(60),
    )
    .unwrap_or_else(|e| panic!("ffmpeg {args:?} failed: {e}"));
}

fn size_of(video: &Path) -> (i64, i64) {
    let p = eidetic_ingest::video::probe(video)
        .unwrap()
        .expect("ffprobe ships with ffmpeg");
    (p.width.unwrap(), p.height.unwrap())
}

fn render_litter(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".eidetic-render-"))
        .collect()
}

#[test]
fn previews_and_failed_renders_leave_the_full_render_alone() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let clip = dir.join("clip.mp4");
    let still = dir.join("still.png");
    let clip_arg = clip.to_str().unwrap();
    let still_arg = still.to_str().unwrap();
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=256x144:rate=30",
        "-t",
        "3",
        "-pix_fmt",
        "yuv420p",
        clip_arg,
    ]);
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=blue:s=256x144",
        "-frames:v",
        "1",
        still_arg,
    ]);

    let project = write_project(
        dir,
        (256, 144),
        "cover",
        &[
            SlotSpec {
                source: clip.clone(),
                kind: "video",
                start: 0.5,
                duration: 1.0,
                transition_in: json!("cut"),
            },
            SlotSpec {
                transition_in: json!({"crossfade": {"secs": 0.3}}),
                ..photo(&still, 1.0)
            },
        ],
    );
    let output = dir.join("reel.mp4");
    let preview = dir.join("reel.preview.mp4");
    let mut mcp = Mcp::start(dir);
    let render = |mcp: &mut Mcp, preview: bool| {
        mcp.call(
            "render",
            json!({"project": project.to_str().unwrap(), "preview": preview}),
        )
    };

    // Renders work under EIDETIC_CACHE_DIR/render and clear up after
    // themselves, whether they succeed or fail.
    let work = dir.join("eidetic-cache/render");

    let full = render(&mut mcp, false).unwrap();
    assert_eq!(full["output"], json!(output));
    assert_eq!(full["size"], json!("256x144"));
    assert_eq!(size_of(&output), (256, 144));
    assert_eq!(listing(&work), Vec::<String>::new());
    let full_bytes = std::fs::read(&output).unwrap();
    let project_bytes = std::fs::read(&project).unwrap();

    // A preview reports where it actually went, and that is not the output.
    let out = render(&mut mcp, true).unwrap();
    assert_eq!(out["output"], json!(preview));
    assert_eq!(out["size"], json!("128x72"));
    assert_eq!(out["preview"], json!(true));
    assert_eq!(size_of(&preview), (128, 72));
    assert_eq!(
        std::fs::read(&output).unwrap(),
        full_bytes,
        "preview clobbered the reel"
    );
    assert_eq!(
        std::fs::read(&project).unwrap(),
        project_bytes,
        "preview edited the project"
    );
    let preview_bytes = std::fs::read(&preview).unwrap();

    // Break the cut (its photo vanished) and render both ways: each fails,
    // each earlier file survives, and no staging directory is left behind.
    std::fs::remove_file(&still).unwrap();
    for as_preview in [false, true] {
        let err = render(&mut mcp, as_preview).unwrap_err();
        assert!(err.contains("segment 2"), "{err}");
    }
    assert_eq!(std::fs::read(&output).unwrap(), full_bytes);
    assert_eq!(std::fs::read(&preview).unwrap(), preview_bytes);
    assert_eq!(std::fs::read(&project).unwrap(), project_bytes);
    assert_eq!(render_litter(dir), Vec::<String>::new());
    assert_eq!(listing(&work), Vec::<String>::new());
}

// ---------------------------------------------------------------------------
// Preview sheets (goals-v0.9.md phase 1)
// ---------------------------------------------------------------------------

/// Every image block anywhere in a tool result.
fn image_blocks(result: &Value) -> Vec<Value> {
    result["content"]
        .as_array()
        .map(|c| c.iter().filter(|b| b["type"] == "image").cloned().collect())
        .unwrap_or_default()
}

fn tool_names(mcp: &mut Mcp) -> Vec<String> {
    mcp.request("tools/list", json!({}))["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

fn listing(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn preview_sheet_is_hidden_and_refused_without_the_opt_in() {
    let home = scratch();
    let dir = home.path();
    let project = four_photos(dir);
    let before = std::fs::read(&project).unwrap();
    let mut mcp = Mcp::start(dir);

    assert!(!tool_names(&mut mcp).contains(&"preview_sheet".to_string()));
    // Called anyway (a client can name a tool it was never offered): an
    // actionable refusal, and no pixels in any block.
    for project in [project.clone(), dir.join("does-not-exist.eidetic.json")] {
        let result = mcp.call_raw(
            "preview_sheet",
            json!({"project": project.to_str().unwrap()}),
        );
        assert_eq!(result["isError"], json!(true), "{result}");
        assert!(image_blocks(&result).is_empty(), "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("--allow-previews"), "{text}");
        // Refused before the project is read: a missing file is not reported.
        assert!(!text.contains("failed to read"), "{text}");
    }
    assert_eq!(std::fs::read(&project).unwrap(), before);
    assert!(listing(&dir.join("tmp")).is_empty());

    // With the opt-in the tool is offered.
    let mut mcp = Mcp::start_with(dir, &["--allow-previews"]);
    assert!(tool_names(&mut mcp).contains(&"preview_sheet".to_string()));
    let help = Command::new(env!("CARGO_BIN_EXE_eidetic"))
        .args(["mcp", "--help"])
        .output()
        .unwrap();
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(help.contains("--allow-previews"), "{help}");
    assert!(help.contains("Off by default"), "{help}");
}

/// Decode the sheet a successful preview_sheet returned, with its metadata.
fn sheet(result: &Value) -> (Value, image::RgbImage) {
    use base64::Engine;
    assert_ne!(result["isError"], json!(true), "{result}");
    let meta: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    let images = image_blocks(result);
    assert_eq!(images.len(), 1, "{result}");
    assert_eq!(images[0]["mimeType"], json!("image/jpeg"));
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(images[0]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        image::guess_format(&bytes).unwrap(),
        image::ImageFormat::Jpeg
    );
    let img = image::load_from_memory(&bytes).unwrap().into_rgb8();
    assert_eq!(
        meta["size"],
        json!(format!("{}x{}", img.width(), img.height()))
    );
    (meta, img)
}

/// Average colour of a 9x9 patch centred at (x, y).
fn patch(img: &image::RgbImage, x: u32, y: u32) -> [u8; 3] {
    let mut sum = [0u32; 3];
    for dy in 0..9 {
        for dx in 0..9 {
            let p = img.get_pixel(x + dx - 4, y + dy - 4).0;
            for c in 0..3 {
                sum[c] += p[c] as u32;
            }
        }
    }
    sum.map(|s| (s / 81) as u8)
}

fn is(rgb: [u8; 3], want: [bool; 3]) -> bool {
    rgb.iter()
        .zip(want)
        .all(|(&v, on)| if on { v > 170 } else { v < 90 })
}

const RED: [bool; 3] = [true, false, false];
const GREEN: [bool; 3] = [false, true, false];
const BLUE: [bool; 3] = [false, false, true];
const YELLOW: [bool; 3] = [true, true, false];
const BLACK: [bool; 3] = [false, false, false];

/// The library directory [`hermetic`] points the server at, created.
/// preview_sheet only decodes sources inside it.
fn library(home: &Path) -> PathBuf {
    let lib = home.join("library");
    std::fs::create_dir_all(&lib).unwrap();
    lib
}

/// A stand-in for ffmpeg and ffprobe, and the marker any run of it leaves:
/// every run appends its arguments to it, one per line.
#[cfg(unix)]
fn fake_ffmpeg(home: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let marker = home.join("subprocess-ran");
    let fake = home.join("fake-ffmpeg.sh");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nexit 1\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    (fake, marker)
}

/// Top-left corner of tile `k` on a sheet of 320x180 tiles, two columns.
fn tile_origin(k: u32) -> (u32, u32) {
    (4 + (k % 2) * 324, 4 + (k / 2) * 224)
}

#[test]
fn preview_sheet_shows_each_slot_as_the_render_frames_it() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let arg = |p: &Path| p.to_str().unwrap().to_string();
    let lib = library(dir);
    // Red for the first second, green for the second, blue for the third:
    // the colour of a tile says which moment it was taken at.
    let clip = lib.join("rgb.mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=red:s=160x90:r=30:d=1",
        "-f",
        "lavfi",
        "-i",
        "color=c=lime:s=160x90:r=30:d=1",
        "-f",
        "lavfi",
        "-i",
        "color=c=blue:s=160x90:r=30:d=1",
        "-filter_complex",
        "[0][1][2]concat=n=3:v=1",
        "-pix_fmt",
        "yuv420p",
        &arg(&clip),
    ]);
    let still = lib.join("yellow.png");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=yellow:s=160x90",
        "-frames:v",
        "1",
        &arg(&still),
    ]);
    // Landscape pixels (red left, blue right) a phone flagged as rotated:
    // the render shows it upright, i.e. portrait with red and blue stacked.
    let flat = lib.join("flat.mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=red:s=80x40:r=30:d=1",
        "-f",
        "lavfi",
        "-i",
        "color=c=blue:s=80x40:r=30:d=1",
        "-filter_complex",
        "[0][1]hstack",
        "-pix_fmt",
        "yuv420p",
        &arg(&flat),
    ]);
    let rotated = lib.join("rotated.mp4");
    ffmpeg(&[
        "-display_rotation",
        "90",
        "-i",
        &arg(&flat),
        "-c",
        "copy",
        &arg(&rotated),
    ]);

    let video = |source: &Path, start: f64, duration: f64, transition_in: Value| SlotSpec {
        source: source.to_path_buf(),
        kind: "video",
        start,
        duration,
        transition_in,
    };
    let project = write_project(
        dir,
        (320, 180),
        "pad",
        &[
            video(&clip, 1.0, 1.0, json!("cut")),
            SlotSpec {
                transition_in: json!({"crossfade": {"secs": 0.5}}),
                ..photo(&still, 2.0)
            },
            video(&clip, 2.0, 0.8, json!({"whip": {"secs": 0.2}})),
            video(&rotated, 0.0, 1.0, json!("cut")),
        ],
    );
    let output = dir.join("reel.mp4");
    std::fs::write(&output, b"the final reel").unwrap();
    let project_bytes = std::fs::read(&project).unwrap();

    let mut mcp = Mcp::start_with(dir, &["--allow-previews"]);
    // After startup, which opens (creates) the database here.
    let files_before = listing(dir);
    let result = mcp.call_raw("preview_sheet", json!({"project": arg(&project)}));
    let (meta, img) = sheet(&result);

    // Midpoints of the played spans; photos have no timestamp to pick.
    let at: Vec<f64> = meta["tiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["at_secs"].as_f64().unwrap())
        .collect();
    assert_eq!(at, vec![1.5, 0.0, 2.4, 0.5]);
    assert_eq!(meta["slots"], json!("1-4 of 4"));
    assert_eq!(meta["next_first"], Value::Null);
    assert_eq!(meta["tiles"][1]["transition_in"], json!("crossfade:0.5"));
    // Four 320x180 tiles with 40px label strips, two by two, 4px gaps.
    assert_eq!(img.dimensions(), (652, 452));

    let centre = |k: u32| {
        let (x, y) = tile_origin(k);
        patch(&img, x + 160, y + 90)
    };
    assert!(is(centre(0), GREEN), "slot 1 at 1.5s: {:?}", centre(0));
    assert!(is(centre(1), YELLOW), "slot 2 photo: {:?}", centre(1));
    assert!(is(centre(2), BLUE), "slot 3 at 2.4s: {:?}", centre(2));

    // Rotated clip: upright means portrait, so the pad frame pillarboxes
    // it (black at the sides) and its two colours are stacked vertically.
    let (x, y) = tile_origin(3);
    assert!(is(patch(&img, x + 20, y + 90), BLACK));
    let (top, bottom) = (patch(&img, x + 160, y + 30), patch(&img, x + 160, y + 150));
    assert!(
        (is(top, RED) && is(bottom, BLUE)) || (is(top, BLUE) && is(bottom, RED)),
        "rotated tile not upright: top {top:?} bottom {bottom:?}"
    );

    // Every tile has a label drawn in its strip.
    for k in 0..4 {
        let (x, y) = tile_origin(k);
        let lit = (x..x + 320)
            .flat_map(|px| (y + 180..y + 220).map(move |py| (px, py)))
            .filter(|&(px, py)| img.get_pixel(px, py).0.iter().all(|&v| v > 200))
            .count();
        assert!(lit > 50, "tile {k} label has {lit} lit pixels");
    }

    // Read-only: the project, the render and the directory are as they
    // were, and the work dir is gone.
    assert_eq!(std::fs::read(&project).unwrap(), project_bytes);
    assert_eq!(std::fs::read(&output).unwrap(), b"the final reel");
    assert_eq!(listing(dir), files_before);
    assert!(listing(&dir.join("tmp")).is_empty());
}

/// Footage whose content lies on its side while its metadata says upright
/// (a phone filming with orientation lock on) is turned with `rotate`, and
/// the frames the render reads come out turned: an 80x40 clip, red left and
/// blue right, turned 90° clockwise stands portrait with red on top; turned
/// -90° with blue on top. The CLI flag takes the same degrees.
#[test]
fn rotate_turns_a_sideways_clip_upright_in_what_the_render_reads() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let arg = |p: &Path| p.to_str().unwrap().to_string();
    let lib = library(dir);
    let flat = lib.join("flat.mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=red:s=80x40:r=30:d=1",
        "-f",
        "lavfi",
        "-i",
        "color=c=blue:s=80x40:r=30:d=1",
        "-filter_complex",
        "[0][1]hstack",
        "-pix_fmt",
        "yuv420p",
        &arg(&flat),
    ]);
    let clip = |transition_in: Value| SlotSpec {
        source: flat.clone(),
        kind: "video",
        start: 0.0,
        duration: 1.0,
        transition_in,
    };
    let project = write_project(
        dir,
        (320, 180),
        "pad",
        &[clip(json!("cut")), clip(json!("cut")), clip(json!("cut"))],
    );

    let mut mcp = Mcp::start_with(dir, &["--allow-previews"]);
    let out = mcp
        .call(
            "edit_reel",
            json!({"project": arg(&project), "ops": [
                {"op": "rotate", "slot": 1, "degrees": 90},
                {"op": "rotate", "slot": 2, "degrees": -90},
            ]}),
        )
        .unwrap();
    // The returned cut list shows the turns the agent asked for.
    let text = out.to_string();
    assert!(text.contains(r#""rotate":90"#), "{text}");
    assert!(text.contains(r#""rotate":270"#), "{text}");
    let slots = saved(&project)["slots"].clone();
    assert_eq!(slots[0]["rotate"], json!(90));
    assert_eq!(slots[1]["rotate"], json!(270));
    assert!(slots[2].get("rotate").is_none(), "{slots}");

    let (_, img) = sheet(&mcp.call_raw("preview_sheet", json!({"project": arg(&project)})));
    let ends = |k: u32| {
        let (x, y) = tile_origin(k);
        (
            patch(&img, x + 20, y + 90),
            patch(&img, x + 160, y + 30),
            patch(&img, x + 160, y + 150),
        )
    };
    let (side, top, bottom) = ends(0);
    assert!(is(side, BLACK), "a turned clip is portrait: {side:?}");
    assert!(
        is(top, RED) && is(bottom, BLUE),
        "90°: top {top:?} bottom {bottom:?}"
    );
    let (side, top, bottom) = ends(1);
    assert!(is(side, BLACK), "{side:?}");
    assert!(
        is(top, BLUE) && is(bottom, RED),
        "-90°: top {top:?} bottom {bottom:?}"
    );
    // The unturned clip still fills the landscape frame side to side.
    let (x, y) = tile_origin(2);
    assert!(is(patch(&img, x + 20, y + 90), RED));
    assert!(is(patch(&img, x + 300, y + 90), BLUE));
    drop(mcp);

    // The CLI takes the same degrees (negative ones included) and undoes
    // a turn with 0; a non-quarter turn is refused without writing.
    let reel_edit = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
        cmd.args(["reel", "edit"]).arg(&project).args(args);
        hermetic(&mut cmd, dir);
        cmd.output().expect("run eidetic reel edit")
    };
    let out = reel_edit(&["--rotate", "1", "0", "--rotate", "3", "-90", "--dry-run"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let slots = saved(&project)["slots"].clone();
    assert!(slots[0].get("rotate").is_none(), "{slots}");
    assert_eq!(slots[2]["rotate"], json!(270));
    let before = std::fs::read(&project).unwrap();
    let out = reel_edit(&["--rotate", "2", "45", "--dry-run"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a quarter turn"));
    assert_eq!(std::fs::read(&project).unwrap(), before);
}

#[test]
fn preview_sheet_pages_long_reels_and_explains_bad_media() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let lib = library(dir);
    let still = lib.join("still.png");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=gray:s=64x36",
        "-frames:v",
        "1",
        still.to_str().unwrap(),
    ]);
    let clip = lib.join("short.mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=64x36:rate=30",
        "-t",
        "1",
        "-pix_fmt",
        "yuv420p",
        clip.to_str().unwrap(),
    ]);
    let mut mcp = Mcp::start_with(dir, &["--allow-previews"]);
    let preview = |mcp: &mut Mcp, project: &Path, first: Option<u32>| {
        let mut args = json!({"project": project.to_str().unwrap()});
        if let Some(f) = first {
            args["first"] = json!(f);
        }
        mcp.call_raw("preview_sheet", args)
    };
    let error_text = |result: &Value| -> String {
        assert_eq!(result["isError"], json!(true), "{result}");
        assert!(image_blocks(result).is_empty(), "{result}");
        result["content"][0]["text"].as_str().unwrap().to_string()
    };

    // 30 slots: a sheet holds 24, and says where the next page starts.
    let slots: Vec<SlotSpec> = (0..30).map(|_| photo(&still, 1.0)).collect();
    let long = write_project(dir, (1080, 1920), "auto", &slots);
    let (meta, img) = sheet(&preview(&mut mcp, &long, None));
    assert_eq!(meta["tiles"].as_array().unwrap().len(), 24);
    assert_eq!(meta["slots"], json!("1-24 of 30"));
    assert_eq!(meta["next_first"], json!(25));
    assert!(
        img.width() <= 2048 && img.height() <= 2048,
        "{:?}",
        img.dimensions()
    );
    let (meta, _) = sheet(&preview(&mut mcp, &long, Some(25)));
    assert_eq!(meta["slots"], json!("25-30 of 30"));
    assert_eq!(meta["tiles"][0]["n"], json!(25));
    for first in [0, 31] {
        let err = error_text(&preview(&mut mcp, &long, Some(first)));
        assert!(err.contains("outside the cut list"), "{err}");
    }

    // Each broken slot is named, with what to do about it.
    let garbage = lib.join("corrupt.png");
    std::fs::write(&garbage, b"not an image at all").unwrap();
    for (slot, want) in [
        (
            photo(&lib.join("gone.png"), 1.0),
            "slot 2's source is missing",
        ),
        (photo(&garbage, 1.0), "ffmpeg could not decode slot 2"),
        (
            SlotSpec {
                source: clip.clone(),
                kind: "video",
                start: 5.0,
                duration: 1.0,
                transition_in: json!("cut"),
            },
            "runs past the end",
        ),
        (photo(&still, -1.0), "unusable duration"),
    ] {
        let project = write_project(dir, (320, 180), "auto", &[photo(&still, 1.0), slot]);
        let before = std::fs::read(&project).unwrap();
        let err = error_text(&preview(&mut mcp, &project, None));
        assert!(err.contains(want), "want {want:?}: {err}");
        assert_eq!(std::fs::read(&project).unwrap(), before);
    }
    assert!(listing(&dir.join("tmp")).is_empty());
}

#[test]
fn preview_sheet_frames_extreme_aspects_within_its_memory_budget() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let arg = |p: &Path| p.to_str().unwrap().to_string();
    let lib = library(dir);
    // A 1 MP sliver. Scaling it to cover a 180x320 tile BEFORE cropping
    // needs a 1280000x320 intermediate (410 MB of luma alone), which the
    // per-grab -max_alloc budget refuses; cropping first needs 9x16.
    let sliver = lib.join("sliver.png");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=red:s=64000x16",
        "-frames:v",
        "1",
        &arg(&sliver),
    ]);
    let clip = lib.join("clip.mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=blue:s=160x90:r=30:d=1",
        "-pix_fmt",
        "yuv420p",
        &arg(&clip),
    ]);
    let scenic = |source: &Path| SlotSpec {
        kind: "photo_scenic",
        ..photo(source, 1.0)
    };
    let video = SlotSpec {
        source: clip.clone(),
        kind: "video",
        start: 0.0,
        duration: 1.0,
        transition_in: json!("cut"),
    };
    let mut mcp = Mcp::start_with(dir, &["--allow-previews"]);

    // Portrait reel (180x320 tiles): cover (photo), blur-fill (scenic).
    let project = write_project(
        dir,
        (1080, 1920),
        "auto",
        &[photo(&sliver, 1.0), scenic(&sliver)],
    );
    let (meta, img) = sheet(&mcp.call_raw("preview_sheet", json!({"project": arg(&project)})));
    assert_eq!(meta["tiles"].as_array().unwrap().len(), 2);
    // The photo tile (first, at 4,4) is the sliver's centre, cover-cropped:
    // all red.
    let c = patch(&img, 4 + 90, 4 + 160);
    assert!(is(c, RED), "cover tile of the sliver: {c:?}");

    // A 10:1 reel makes 320x32 tiles, too small for the render's blur
    // radius of 20: blur-fill must still work for videos and scenic photos.
    let project = write_project(
        dir,
        (3200, 320),
        "blur",
        &[video, scenic(&sliver), photo(&sliver, 1.0)],
    );
    let (meta, img) = sheet(&mcp.call_raw("preview_sheet", json!({"project": arg(&project)})));
    assert_eq!(meta["tiles"].as_array().unwrap().len(), 3);
    assert!(img.width() <= 2048 && img.height() <= 2048);
    assert!(listing(&dir.join("tmp")).is_empty());
}

#[cfg(unix)]
#[test]
fn preview_sheet_refuses_sources_outside_the_library() {
    use std::os::unix::fs::symlink;
    let home = scratch();
    let dir = home.path();
    let (fake, marker) = fake_ffmpeg(dir);
    let mut mcp = Mcp::start_env(
        dir,
        &["--allow-previews"],
        &[
            ("EIDETIC_FFMPEG_PATH", fake.as_path()),
            ("EIDETIC_FFPROBE_PATH", fake.as_path()),
        ],
    );
    let lib = library(dir);
    let outside = dir.join("outside");
    std::fs::create_dir(&outside).unwrap();
    let secret = outside.join("secret.png");
    std::fs::write(&secret, b"TOP-SECRET-PIXELS").unwrap();
    let ok = lib.join("ok.png");
    std::fs::write(&ok, b"not decoded").unwrap();
    symlink(&secret, lib.join("link.png")).unwrap();
    symlink(&outside, lib.join("sub")).unwrap();

    let refuse = |mcp: &mut Mcp, slots: &[SlotSpec], want: &str| {
        let project = write_project(dir, (320, 180), "auto", slots);
        let before = std::fs::read(&project).unwrap();
        let result = mcp.call_raw(
            "preview_sheet",
            json!({"project": project.to_str().unwrap()}),
        );
        assert_eq!(result["isError"], json!(true), "{result}");
        assert!(image_blocks(&result).is_empty(), "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(want), "want {want:?}: {text}");
        assert!(!text.contains("TOP-SECRET"), "{text}");
        assert!(!marker.exists(), "ffmpeg ran before refusing: {text}");
        assert_eq!(std::fs::read(&project).unwrap(), before);
        assert!(listing(&dir.join("tmp")).is_empty());
    };
    for source in [
        secret.clone(),
        lib.join("..").join("outside").join("secret.png"),
        lib.join("link.png"),
        lib.join("sub").join("secret.png"),
    ] {
        refuse(
            &mut mcp,
            &[photo(&ok, 1.0), photo(&source, 1.0)],
            "slot 2's source is outside the library",
        );
    }
    refuse(
        &mut mcp,
        &[photo(&ok, 1.0), photo(&outside.join("nope.png"), 1.0)],
        "slot 2's source is missing",
    );
    refuse(
        &mut mcp,
        &[photo(&ok, 1.0), photo(&lib, 1.0)],
        "slot 2's source is not a regular file",
    );
    // The whole project is checked, not only the page the sheet shows.
    let mut long: Vec<SlotSpec> = (0..29).map(|_| photo(&ok, 1.0)).collect();
    long.push(photo(&secret, 1.0));
    refuse(&mut mcp, &long, "slot 30's source is outside the library");

    // The marker is live: an all-library project does reach ffmpeg, which
    // opens the resolved file, not the link the project names.
    let alias = lib.join("alias.png");
    symlink(&ok, &alias).unwrap();
    let project = write_project(dir, (320, 180), "auto", &[photo(&alias, 1.0)]);
    let err = mcp
        .call(
            "preview_sheet",
            json!({"project": project.to_str().unwrap()}),
        )
        .unwrap_err();
    assert!(err.contains("ffmpeg could not decode slot 1"), "{err}");
    let args = std::fs::read_to_string(&marker).expect("the fake ffmpeg never ran");
    let args: Vec<&str> = args.lines().collect();
    let input = args.iter().position(|a| *a == "-i").map(|i| args[i + 1]);
    let real = std::fs::canonicalize(&ok).unwrap();
    assert_eq!(input, Some(real.to_str().unwrap()), "{args:?}");
}

#[cfg(unix)]
#[test]
fn preview_sheet_shows_library_media_reached_through_a_symlink() {
    use eidetic_ingest::thumbnail::{ThumbSize, thumbnail_path};
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let real = dir.join("real-library");
    let link = dir.join("library-link");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    // Laid out the way ingest stores media: content-addressed originals,
    // medium thumbnails under .thumbs.
    let stored = |byte: u8, ext: &str| {
        let hash = eidetic_core::Sha256::from_hex(&format!("{byte:02x}").repeat(32)).unwrap();
        let hex = hash.to_string();
        let path = link
            .join(&hex[..2])
            .join(&hex[2..4])
            .join(format!("{hex}.{ext}"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        (path, hash)
    };
    let still = |path: &Path, colour: &str| {
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            &format!("color=c={colour}:s=160x90"),
            "-frames:v",
            "1",
            path.to_str().unwrap(),
        ]);
    };
    let (clip, _) = stored(0xab, "mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=160x90:rate=30",
        "-t",
        "2",
        "-pix_fmt",
        "yuv420p",
        clip.to_str().unwrap(),
    ]);
    let (original, hash) = stored(0xcd, "png");
    still(&original, "red");
    let thumb = thumbnail_path(&link, &hash, ThumbSize::Medium);
    std::fs::create_dir_all(thumb.parent().unwrap()).unwrap();
    still(&thumb, "red");
    let (plain, _) = stored(0xef, "png");
    still(&plain, "blue");
    let via_real = real.join(plain.strip_prefix(&link).unwrap());

    let project = write_project(
        dir,
        (320, 180),
        "auto",
        &[
            SlotSpec {
                source: clip,
                kind: "video",
                start: 0.5,
                duration: 1.0,
                transition_in: json!("cut"),
            },
            photo(&thumb, 1.0),
            photo(&plain, 1.0),
            photo(&via_real, 1.0),
        ],
    );
    let mut mcp = Mcp::start_env(
        dir,
        &["--allow-previews"],
        &[("EIDETIC_LIBRARY_DIR", link.as_path())],
    );
    let (meta, _) = sheet(&mcp.call_raw(
        "preview_sheet",
        json!({"project": project.to_str().unwrap()}),
    ));
    assert_eq!(meta["tiles"].as_array().unwrap().len(), 4);
    assert!(listing(&dir.join("tmp")).is_empty());
}

#[test]
fn preview_sheet_refuses_project_paths_it_cannot_read_boundedly() {
    let home = scratch();
    let dir = home.path();
    let mut mcp = Mcp::start_with(dir, &["--allow-previews"]);
    let mut refuse = |path: &Path, want: &str| {
        let result = mcp.call_raw("preview_sheet", json!({"project": path.to_str().unwrap()}));
        assert_eq!(result["isError"], json!(true), "{result}");
        assert!(image_blocks(&result).is_empty());
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(want), "want {want:?}: {text}");
    };

    // Bigger than any project: refused after reading at most the cap.
    let huge = dir.join("huge.eidetic.json");
    std::fs::write(&huge, vec![b' '; 9 << 20]).unwrap();
    refuse(&huge, "larger than");
    // Not a regular file.
    refuse(dir, "not a regular file");
    // A FIFO with no writer: opening it would block forever.
    let fifo = dir.join("fifo.eidetic.json");
    if Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .is_ok_and(|s| s.success())
    {
        refuse(&fifo, "not a regular file");
    } else {
        eprintln!("skipping the FIFO case: mkfifo unavailable");
    }
}

// ---------------------------------------------------------------------------
// Project paths from the agent: bounded reads, range checks
// ---------------------------------------------------------------------------

/// Every MCP tool that reads a project, called on `project`. edit_reel
/// retimes slot 1, which probes the source when that slot is a video.
fn project_tool_calls(project: &Path) -> Vec<(&'static str, Value)> {
    let p = project.to_str().unwrap();
    vec![
        (
            "edit_reel",
            json!({"project": p, "ops": [{"op": "retime", "slot": 1, "secs": 1.0}]}),
        ),
        ("render", json!({"project": p, "preview": false})),
        ("render", json!({"project": p, "preview": true})),
        ("export_otio", json!({"project": p})),
        ("preview_sheet", json!({"project": p})),
    ]
}

/// What a path holds, comparable across calls: a directory's listing, a
/// FIFO's kind, or a file's bytes.
#[cfg(unix)]
fn contents(path: &Path) -> Vec<u8> {
    use std::os::unix::fs::FileTypeExt;
    let meta = std::fs::symlink_metadata(path).unwrap();
    if meta.is_dir() {
        listing(path).join("\n").into_bytes()
    } else if meta.file_type().is_fifo() {
        b"<fifo>".to_vec()
    } else {
        std::fs::read(path).unwrap()
    }
}

/// Outputs a project in `dir` could write, with recognisable bytes.
fn write_sentinels(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    ["reel.mp4", "reel.preview.mp4", "reel.otio"]
        .iter()
        .map(|name| {
            let path = dir.join(name);
            let bytes = format!("sentinel {name}").into_bytes();
            std::fs::write(&path, &bytes).unwrap();
            (path, bytes)
        })
        .collect()
}

#[cfg(unix)]
#[test]
fn every_project_tool_refuses_unreadable_projects_without_writing() {
    let home = scratch();
    let dir = home.path().join("work");
    std::fs::create_dir(&dir).unwrap();
    let sentinels = write_sentinels(&dir);

    let huge = dir.join("huge.eidetic.json");
    std::fs::write(&huge, vec![b' '; 9 << 20]).unwrap();
    let subdir = dir.join("a-directory.eidetic.json");
    std::fs::create_dir(&subdir).unwrap();
    let not_a_project = dir.join("hello.eidetic.json");
    std::fs::write(&not_a_project, br#"{"hello":1}"#).unwrap();
    let truncated = dir.join("truncated.eidetic.json");
    let whole = std::fs::read(four_photos(&dir)).unwrap();
    std::fs::write(&truncated, &whole[..whole.len() / 2]).unwrap();
    let mut cases = vec![
        (huge, "larger than"),
        (subdir, "not a regular file"),
        (not_a_project, "not a reel project file"),
        (truncated, "not a reel project file"),
    ];
    // A FIFO with no writer: opening it for reading would block forever.
    let fifo = dir.join("fifo.eidetic.json");
    if Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .is_ok_and(|s| s.success())
    {
        cases.push((fifo, "not a regular file"));
    } else {
        eprintln!("skipping the FIFO case: mkfifo unavailable");
    }

    let mut mcp = Mcp::start_with(home.path(), &["--allow-previews"]);
    let files_before = listing(&dir);
    for (project, want) in &cases {
        let before = contents(project);
        for (tool, args) in project_tool_calls(project) {
            let err = mcp.call(tool, args.clone()).unwrap_err();
            assert!(err.contains(want), "{tool} {args}: want {want:?}: {err}");
            assert_eq!(contents(project), before, "{tool} changed {project:?}");
            for (path, bytes) in &sentinels {
                assert_eq!(
                    &std::fs::read(path).unwrap(),
                    bytes,
                    "{tool} wrote {path:?}"
                );
            }
            assert_eq!(listing(&dir), files_before, "{tool} {args}");
            assert!(listing(&home.path().join("tmp")).is_empty(), "{tool}");
        }
    }
}

#[cfg(unix)]
#[test]
fn every_project_tool_refuses_out_of_range_projects_before_any_subprocess() {
    let home = scratch();
    let dir = home.path().join("work");
    std::fs::create_dir(&dir).unwrap();
    let (fake, marker) = fake_ffmpeg(home.path());
    let mut mcp = Mcp::start_env(
        home.path(),
        &["--allow-previews"],
        &[
            ("EIDETIC_FFMPEG_PATH", fake.as_path()),
            ("EIDETIC_FFPROBE_PATH", fake.as_path()),
        ],
    );

    let clip = dir.join("clip.mp4");
    let still = dir.join("still.png");
    std::fs::write(&clip, b"not decoded").unwrap();
    std::fs::write(&still, b"not decoded").unwrap();
    // Slot 1 is a video, so a retime or an OTIO export would probe it.
    let valid = || {
        let path = write_project(
            &dir,
            (320, 180),
            "auto",
            &[
                SlotSpec {
                    source: clip.clone(),
                    kind: "video",
                    start: 0.5,
                    duration: 1.0,
                    transition_in: json!("cut"),
                },
                photo(&still, 1.0),
            ],
        );
        let project = saved(&path);
        (path, project)
    };
    let sentinels = write_sentinels(&dir);

    let many = vec![valid().1["slots"][1].clone(); 2001];
    type Breaker = Box<dyn Fn(&mut Value)>;
    let cases: Vec<(&str, Breaker)> = vec![
        (
            "frame 0x180 is outside",
            Box::new(|p| p["width"] = json!(0)),
        ),
        (
            "frame 100000x180 is outside",
            Box::new(|p| p["width"] = json!(100000)),
        ),
        ("has no slots", Box::new(|p| p["slots"] = json!([]))),
        (
            "2001 slots; at most 2000",
            Box::new(move |p| p["slots"] = json!(many)),
        ),
        (
            "slot 1 has an unusable duration (-1)",
            Box::new(|p| p["slots"][0]["duration"] = json!(-1.0)),
        ),
        // Finite and positive, so only the total refuses it.
        (
            "the reel runs",
            Box::new(|p| p["slots"][0]["duration"] = json!(1e308)),
        ),
        (
            "slot 1 has an unusable start (-2)",
            Box::new(|p| p["slots"][0]["start"] = json!(-2.0)),
        ),
        (
            "slot 2's transition lasts 99s",
            Box::new(|p| p["slots"][1]["transition_in"] = json!({"crossfade": {"secs": 99.0}})),
        ),
    ];
    for (want, break_it) in &cases {
        let (path, mut project) = valid();
        break_it(&mut project);
        std::fs::write(&path, serde_json::to_vec_pretty(&project).unwrap()).unwrap();
        let before = std::fs::read(&path).unwrap();
        for (tool, args) in project_tool_calls(&path) {
            let err = mcp.call(tool, args.clone()).unwrap_err();
            assert!(err.contains("is out of range"), "{tool}: {err}");
            assert!(err.contains(want), "{tool}: want {want:?}: {err}");
            assert!(!marker.exists(), "{tool} started a subprocess for {want:?}");
            assert_eq!(std::fs::read(&path).unwrap(), before, "{tool} wrote");
            for (out, bytes) in &sentinels {
                assert_eq!(&std::fs::read(out).unwrap(), bytes, "{tool} wrote {out:?}");
            }
        }
    }

    // An edit that would leave a valid project out of range saves nothing.
    for op in [
        json!({"op": "retime", "slot": 2, "secs": 100000.0}),
        json!({"op": "transition", "slot": 2, "style": "crossfade:nan"}),
    ] {
        let (path, _) = valid();
        let before = std::fs::read(&path).unwrap();
        let err = mcp
            .call(
                "edit_reel",
                json!({"project": path.to_str().unwrap(), "ops": [op]}),
            )
            .unwrap_err();
        assert!(
            err.contains("out of range; nothing was saved"),
            "{op}: {err}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before, "{op} wrote");
    }
    assert!(!marker.exists());

    // The marker is live: a valid project's export does probe its video.
    // The sentinel is no export of this project, so it would be refused.
    std::fs::remove_file(dir.join("reel.otio")).unwrap();
    let (path, _) = valid();
    mcp.call("export_otio", json!({"project": path.to_str().unwrap()}))
        .unwrap();
    assert!(marker.exists(), "the fake ffprobe never ran");
}

#[test]
fn legacy_projects_still_load_and_edit_through_mcp() {
    let home = scratch();
    let dir = home.path();
    let (p0, p1) = (dir.join("p0.png"), dir.join("p1.png"));
    let track = dir.join("track.wav");
    // The v0.8 shape: a grid without tracker, model or fallback; photo
    // slots without start, score, pinned, transition_in, motion, geometry
    // or near_duplicates.
    let legacy = json!({
        "version": 1,
        "created": "2026-08-01T10:00:00Z",
        "modified": "2026-08-01T10:00:00Z",
        "prompt": "rafting",
        "width": 320, "height": 180, "frame": "auto",
        "audio": track,
        "grid": {"bpm": 120.0, "beats": [0.0, 0.5, 1.0, 1.5, 2.0],
                 "downbeats": [0, 4], "high_energy": [[1.0, 2.0]]},
        "output": dir.join("reel.mp4"),
        "slots": [
            {"asset": uuid::Uuid::new_v4().to_string(), "source": p0,
             "kind": "photo", "duration": 1.0},
            {"asset": uuid::Uuid::new_v4().to_string(), "source": p1,
             "kind": "photo", "duration": 1.0},
        ],
    });
    let project = dir.join("reel.eidetic.json");
    std::fs::write(&project, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
    let arg = project.to_str().unwrap();
    let mut mcp = Mcp::start(dir);

    // No id yet: writing tools say how to adopt it, and write nothing.
    let before = listing(dir);
    for (tool, args) in [
        ("render", json!({"project": arg, "preview": true})),
        ("export_otio", json!({"project": arg})),
    ] {
        let err = mcp.call(tool, args).unwrap_err();
        assert!(err.contains("has no project id"), "{tool}: {err}");
        assert!(err.contains(r#""ops":[]"#), "{tool}: {err}");
        assert!(err.contains(&format!("call {tool} again")), "{tool}: {err}");
        assert_eq!(listing(dir), before, "{tool} wrote");
    }

    let ops = json!([
        {"op": "pin", "slot": 1},
        {"op": "transition", "slot": 2, "style": "crossfade:0.4"},
    ]);
    let out = mcp
        .call("edit_reel", json!({"project": arg, "ops": ops}))
        .unwrap();
    assert_eq!(out["slots"][0]["pinned"], json!(true));
    assert_eq!(out["adopted"], json!(true));
    let disk = saved(&project);
    assert!(disk["id"].is_string(), "edit_reel adopted it: {disk}");
    assert_eq!(disk["slots"][0]["pinned"], json!(true));
    assert_eq!(
        disk["slots"][1]["transition_in"]["crossfade"]["secs"],
        json!(0.4)
    );
    assert_eq!(disk["grid"]["bpm"], json!(120.0));

    let out = mcp.call("export_otio", json!({"project": arg})).unwrap();
    assert_eq!(out["otio"], json!(dir.join("reel.otio")));
    assert!(dir.join("reel.otio").is_file());

    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping the legacy render: ffmpeg not installed");
        return;
    }
    for (path, colour) in [(&p0, "red"), (&p1, "blue")] {
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            &format!("color=c={colour}:s=320x180"),
            "-frames:v",
            "1",
            path.to_str().unwrap(),
        ]);
    }
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=3",
        track.to_str().unwrap(),
    ]);
    let out = mcp
        .call("render", json!({"project": arg, "preview": true}))
        .unwrap();
    assert_eq!(out["output"], json!(dir.join("reel.preview.mp4")));
    assert_eq!(size_of(&dir.join("reel.preview.mp4")), (160, 90));
}

// ---------------------------------------------------------------------------
// Output ownership: what MCP tools may replace
// ---------------------------------------------------------------------------

/// The three writes a loaded project asks for, by the path each targets.
fn write_calls(project: &Path) -> Vec<(&'static str, Value, &'static str)> {
    let p = project.to_str().unwrap();
    vec![
        (
            "render",
            json!({"project": p, "preview": false}),
            "reel.mp4",
        ),
        (
            "render",
            json!({"project": p, "preview": true}),
            "reel.preview.mp4",
        ),
        ("export_otio", json!({"project": p}), "reel.otio"),
    ]
}

/// Staging leftovers of a render or an export.
fn write_litter(dir: &Path) -> Vec<String> {
    listing(dir)
        .into_iter()
        .filter(|n| n.starts_with(".eidetic-render-") || n.starts_with(".eidetic-otio-"))
        .collect()
}

/// The comment tag of a video, as ffprobe reads it.
fn comment_tag(video: &Path) -> String {
    let ffprobe = eidetic_ingest::video::ffprobe().expect("ffprobe ships with ffmpeg");
    let out = Command::new(ffprobe)
        .args(["-v", "error", "-show_entries", "format_tags=comment"])
        .args(["-of", "default=noprint_wrappers=1:nokey=1"])
        .arg(video)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Two synthetic stills and a project cutting them, output `dir/reel.mp4`.
fn two_photo_project(dir: &Path) -> PathBuf {
    let (p0, p1) = (dir.join("p0.png"), dir.join("p1.png"));
    for (path, colour) in [(&p0, "red"), (&p1, "blue")] {
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            &format!("color=c={colour}:s=160x90"),
            "-frames:v",
            "1",
            path.to_str().unwrap(),
        ]);
    }
    write_project(dir, (160, 90), "auto", &[photo(&p0, 0.6), photo(&p1, 0.6)])
}

/// A short real mp4 at `path`, with `comment` as its tag when given.
fn video_at(path: &Path, comment: Option<&str>) {
    let tag = comment.map(|c| format!("comment={c}"));
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=64x36:rate=30",
        "-t",
        "0.5",
        "-pix_fmt",
        "yuv420p",
    ];
    if let Some(tag) = &tag {
        args.extend(["-metadata", tag.as_str()]);
    }
    args.push(path.to_str().unwrap());
    ffmpeg(&args);
}

#[test]
fn foreign_files_at_every_destination_are_refused_byte_identical() {
    let home = scratch();
    let dir = home.path();
    let project = four_photos(dir);
    let sentinels = write_sentinels(dir);
    let mut mcp = Mcp::start(dir);

    for (tool, args, name) in write_calls(&project) {
        let err = mcp.call(tool, args.clone()).unwrap_err();
        let dest = dir.join(name);
        assert!(
            err.contains(&dest.display().to_string()),
            "{tool} {args}: {err}"
        );
        assert!(err.contains("nothing was written"), "{tool} {args}: {err}");
        if eidetic_ingest::video::ffprobe().is_some() {
            assert!(
                err.contains("was not written by Eidetic for this project"),
                "{tool} {args}: {err}"
            );
            assert!(err.contains("move or delete it"), "{tool} {args}: {err}");
        }
        for (path, bytes) in &sentinels {
            assert_eq!(
                &std::fs::read(path).unwrap(),
                bytes,
                "{tool} wrote {path:?}"
            );
        }
        assert_eq!(write_litter(dir), Vec::<String>::new(), "{tool}");
    }

    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping the real-media cases: ffmpeg not installed");
        return;
    }
    // Real media that is not this project's: an untagged video, a video
    // tagged for another project, an export of another project.
    let other = uuid::Uuid::new_v4();
    video_at(&dir.join("reel.mp4"), None);
    video_at(
        &dir.join("reel.preview.mp4"),
        Some(&format!("eidetic-project:{other}")),
    );
    let mut foreign_otio =
        json!({"OTIO_SCHEMA": "Timeline.1", "metadata": {"eidetic_project": other}});
    std::fs::write(dir.join("reel.otio"), foreign_otio.to_string()).unwrap();
    let before: Vec<Vec<u8>> = ["reel.mp4", "reel.preview.mp4", "reel.otio"]
        .iter()
        .map(|n| std::fs::read(dir.join(n)).unwrap())
        .collect();
    for (tool, args, _) in write_calls(&project) {
        let err = mcp.call(tool, args.clone()).unwrap_err();
        assert!(
            err.contains("was not written by Eidetic for this project"),
            "{tool} {args}: {err}"
        );
    }
    for (name, bytes) in ["reel.mp4", "reel.preview.mp4", "reel.otio"]
        .iter()
        .zip(&before)
    {
        assert_eq!(
            &std::fs::read(dir.join(name)).unwrap(),
            bytes,
            "{name} changed"
        );
    }
    assert_eq!(write_litter(dir), Vec::<String>::new());
    // The id alone, with no "metadata" around it, proves nothing either.
    foreign_otio = json!({"eidetic_project": saved(&project)["id"]});
    std::fs::write(dir.join("reel.otio"), foreign_otio.to_string()).unwrap();
    let err = mcp
        .call("export_otio", json!({"project": project.to_str().unwrap()}))
        .unwrap_err();
    assert!(err.contains("was not written by Eidetic"), "{err}");
}

/// A stand-in ffprobe that replaces `victim` with `replacement` when run,
/// as if someone else rewrote the file mid-call, then fails.
#[cfg(unix)]
fn replacing_ffprobe(home: &Path, victim: &Path, replacement: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let fake = home.join("replacing-ffprobe.sh");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\ncp '{}' '{}'\nexit 1\n",
            replacement.display(),
            victim.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    fake
}

#[cfg(unix)]
#[test]
fn edit_reel_never_saves_over_a_file_that_replaced_its_project() {
    let home = scratch();
    let dir = home.path();
    let project = write_project(
        dir,
        (320, 180),
        "auto",
        &[SlotSpec {
            source: dir.join("clip.mp4"),
            kind: "video",
            start: 0.0,
            duration: 1.0,
            transition_in: json!("cut"),
        }],
    );
    // Loaded without an id, so this edit also adopts it. Its replacement is
    // either another id-less project or not a project at all.
    let mut legacy = saved(&project);
    legacy.as_object_mut().unwrap().remove("id");
    let loaded = serde_json::to_vec_pretty(&legacy).unwrap();
    let mut other = legacy.clone();
    other["prompt"] = json!("someone else's reel");
    let replacements = [
        (
            "other-project.json",
            serde_json::to_vec_pretty(&other).unwrap(),
        ),
        ("not-a-project.json", br#"{"not": "this project"}"#.to_vec()),
    ];
    for (name, bytes) in replacements {
        std::fs::write(&project, &loaded).unwrap();
        let replacement = dir.join(name);
        std::fs::write(&replacement, &bytes).unwrap();
        // Retiming a video probes it, which is when the file gets replaced.
        let fake = replacing_ffprobe(dir, &project, &replacement);
        let mut mcp = Mcp::start_env(dir, &[], &[("EIDETIC_FFPROBE_PATH", fake.as_path())]);
        let err = mcp
            .call(
                "edit_reel",
                json!({"project": project.to_str().unwrap(),
                       "ops": [{"op": "retime", "slot": 1, "secs": 0.8}]}),
            )
            .unwrap_err();
        assert!(
            err.contains("no longer the project this call loaded"),
            "{name}: {err}"
        );
        assert!(err.contains("nothing was saved"), "{name}: {err}");
        assert!(
            err.contains(&project.display().to_string()),
            "{name}: {err}"
        );
        assert_eq!(std::fs::read(&project).unwrap(), bytes, "{name}");
        assert!(
            !listing(dir)
                .iter()
                .any(|n| n.starts_with(".eidetic-project-")),
            "{name}: {:?}",
            listing(dir)
        );
    }
}

/// A stand-in ffmpeg that puts a foreign file at `victim` when it is not
/// there yet, as if someone else created it mid-render, then runs the real
/// ffmpeg.
#[cfg(unix)]
fn intruding_ffmpeg(home: &Path, victim: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let real = eidetic_ingest::video::ffmpeg().expect("the caller checked for ffmpeg");
    let fake = home.join("intruding-ffmpeg.sh");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\n[ -e '{v}' ] || printf 'someone else' > '{v}'\nexec '{}' \"$@\"\n",
            real.display(),
            v = victim.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    fake
}

#[cfg(unix)]
#[test]
fn render_never_replaces_a_file_that_appeared_while_it_ran() {
    if eidetic_ingest::video::ffmpeg().is_none() || eidetic_ingest::video::ffprobe().is_none() {
        eprintln!("skipping: ffmpeg or ffprobe not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let project = two_photo_project(dir);
    for (preview, name) in [(false, "reel.mp4"), (true, "reel.preview.mp4")] {
        let victim = dir.join(name);
        let fake = intruding_ffmpeg(dir, &victim);
        let mut mcp = Mcp::start_env(dir, &[], &[("EIDETIC_FFMPEG_PATH", fake.as_path())]);
        let err = mcp
            .call(
                "render",
                json!({"project": project.to_str().unwrap(), "preview": preview}),
            )
            .unwrap_err();
        assert!(
            err.contains("was not written by Eidetic for this project"),
            "{name}: {err}"
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"someone else", "{name}");
        assert_eq!(write_litter(dir), Vec::<String>::new(), "{name}");
    }
}

#[cfg(unix)]
#[test]
fn export_otio_never_replaces_a_file_that_appeared_while_it_probed() {
    let home = scratch();
    let dir = home.path();
    let project = write_project(
        dir,
        (320, 180),
        "auto",
        &[SlotSpec {
            source: dir.join("clip.mp4"),
            kind: "video",
            start: 0.0,
            duration: 1.0,
            transition_in: json!("cut"),
        }],
    );
    let victim = dir.join("reel.otio");
    let foreign = dir.join("foreign.otio");
    std::fs::write(&foreign, b"someone else's timeline").unwrap();
    // Building the timeline probes the video slot, which is when the file
    // appears.
    let fake = replacing_ffprobe(dir, &victim, &foreign);
    let mut mcp = Mcp::start_env(dir, &[], &[("EIDETIC_FFPROBE_PATH", fake.as_path())]);
    let err = mcp
        .call("export_otio", json!({"project": project.to_str().unwrap()}))
        .unwrap_err();
    assert!(
        err.contains("was not written by Eidetic for this project"),
        "{err}"
    );
    assert_eq!(std::fs::read(&victim).unwrap(), b"someone else's timeline");
    assert_eq!(write_litter(dir), Vec::<String>::new());
}

#[cfg(unix)]
#[test]
fn symlinked_destinations_are_refused_without_touching_targets() {
    use std::os::unix::fs::symlink;
    let home = scratch();
    let work = home.path().join("work");
    let victims = home.path().join("victims");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&victims).unwrap();
    let project = four_photos(&work);
    let mut mcp = Mcp::start(home.path());

    // Each destination is a link: two to files that must not change, one
    // dangling into a directory where nothing may appear.
    for name in ["reel.mp4", "reel.preview.mp4"] {
        let victim = victims.join(name);
        std::fs::write(&victim, format!("victim {name}")).unwrap();
        symlink(&victim, work.join(name)).unwrap();
    }
    symlink(victims.join("new.otio"), work.join("reel.otio")).unwrap();
    let victims_before = listing(&victims);
    let check_untouched = |what: &str| {
        assert_eq!(listing(&victims), victims_before, "{what}");
        for name in ["reel.mp4", "reel.preview.mp4"] {
            assert_eq!(
                std::fs::read(victims.join(name)).unwrap(),
                format!("victim {name}").into_bytes(),
                "{what}"
            );
        }
    };
    for (tool, args, name) in write_calls(&project) {
        let err = mcp.call(tool, args.clone()).unwrap_err();
        let link = work.join(name);
        assert!(
            err.contains(&format!("{} is a symbolic link", link.display())),
            "{tool} {args}: {err}"
        );
        assert!(err.contains("nothing was written"), "{tool} {args}: {err}");
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        check_untouched(tool);
    }
    assert_eq!(write_litter(&work), Vec::<String>::new());

    // The output's directory is reached through a link.
    let linked_dir = home.path().join("linked");
    symlink(&victims, &linked_dir).unwrap();
    let mut through = saved(&project);
    through["output"] = json!(linked_dir.join("other.mp4"));
    let through_path = work.join("through.eidetic.json");
    std::fs::write(&through_path, through.to_string()).unwrap();
    for (tool, args, _) in write_calls(&through_path) {
        let err = mcp.call(tool, args.clone()).unwrap_err();
        assert!(
            err.contains(&format!("{} is a symbolic link", linked_dir.display())),
            "{tool} {args}: {err}"
        );
        assert!(
            err.contains(&format!("resolves to {}", victims.display())),
            "{err}"
        );
        check_untouched(tool);
    }

    // The project file itself is a link: edit_reel will not save through it.
    let real_project = victims.join("real.eidetic.json");
    std::fs::copy(&project, &real_project).unwrap();
    let link = work.join("link.eidetic.json");
    symlink(&real_project, &link).unwrap();
    let before = std::fs::read(&real_project).unwrap();
    let err = mcp
        .call(
            "edit_reel",
            json!({"project": link.to_str().unwrap(), "ops": [{"op": "pin", "slot": 1}]}),
        )
        .unwrap_err();
    assert!(err.contains("is a symbolic link"), "{err}");
    assert_eq!(std::fs::read(&real_project).unwrap(), before);
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
}

#[test]
fn nothing_is_written_into_the_library_directory() {
    let home = scratch();
    let dir = home.path();
    let lib = library(dir);
    let project = four_photos(dir);
    let mut inside = saved(&project);
    inside["output"] = json!(lib.join("reel.mp4"));
    let inside_path = dir.join("inside.eidetic.json");
    std::fs::write(&inside_path, inside.to_string()).unwrap();
    // An export carrying this very project's id is still not replaced
    // there: an imported file keeps its tag, so a tag proves nothing about
    // a library file.
    let owned_otio =
        json!({"OTIO_SCHEMA": "Timeline.1", "metadata": {"eidetic_project": inside["id"]}});
    std::fs::write(lib.join("reel.otio"), owned_otio.to_string()).unwrap();
    let lib_before = listing(&lib);
    let mut mcp = Mcp::start(dir);
    for (tool, args, _) in write_calls(&inside_path) {
        let err = mcp.call(tool, args.clone()).unwrap_err();
        assert!(
            err.contains("inside the library directory"),
            "{tool} {args}: {err}"
        );
        assert!(err.contains("nothing was written"), "{tool} {args}: {err}");
        assert_eq!(listing(&lib), lib_before, "{tool}");
    }
    assert_eq!(
        std::fs::read(lib.join("reel.otio")).unwrap(),
        owned_otio.to_string().into_bytes()
    );

    // A project file inside the library is not saved back either.
    let lib_project = lib.join("reel.eidetic.json");
    std::fs::copy(&project, &lib_project).unwrap();
    let before = std::fs::read(&lib_project).unwrap();
    let err = mcp
        .call(
            "edit_reel",
            json!({"project": lib_project.to_str().unwrap(), "ops": [{"op": "pin", "slot": 1}]}),
        )
        .unwrap_err();
    assert!(err.contains("inside the library directory"), "{err}");
    assert_eq!(std::fs::read(&lib_project).unwrap(), before);
}

#[cfg(unix)]
#[test]
fn the_library_is_recognised_through_a_symlinked_library_setting() {
    let home = scratch();
    let dir = home.path();
    let real = dir.join("real-library");
    std::fs::create_dir(&real).unwrap();
    let link = dir.join("library-link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let project = four_photos(dir);
    let mut inside = saved(&project);
    inside["output"] = json!(real.join("reel.mp4"));
    std::fs::write(&project, inside.to_string()).unwrap();
    let mut mcp = Mcp::start_env(dir, &[], &[("EIDETIC_LIBRARY_DIR", link.as_path())]);
    for (tool, args, _) in write_calls(&project) {
        let err = mcp.call(tool, args.clone()).unwrap_err();
        assert!(
            err.contains("inside the library directory"),
            "{tool} {args}: {err}"
        );
        assert!(listing(&real).is_empty(), "{tool}");
    }
}

#[test]
fn create_reel_refuses_unwritable_outputs_before_planning() {
    let home = scratch();
    let dir = home.path();
    let lib = library(dir);
    std::fs::write(dir.join("taken.mp4"), b"someone's video").unwrap();
    std::fs::write(dir.join("kept.eidetic.json"), b"{}").unwrap();
    std::fs::write(dir.join("many.v2.mp4"), b"someone's video").unwrap();
    let mut cases = vec![
        (
            lib.join("reel.mp4"),
            None,
            "inside the library directory".to_string(),
        ),
        (
            dir.join("taken.mp4"),
            None,
            format!(
                "{} already exists; pick a different output",
                dir.join("taken.mp4").display()
            ),
        ),
        (
            dir.join("kept.mp4"),
            None,
            "kept.eidetic.json already exists; edit it with edit_reel".to_string(),
        ),
        (
            dir.join("many.mp4"),
            Some(2),
            "many.v2.mp4 already exists".to_string(),
        ),
        (
            dir.join("sub").join("..").join("up.mp4"),
            None,
            "contains `..`".to_string(),
        ),
    ];
    #[cfg(unix)]
    {
        let linked = dir.join("linked");
        std::os::unix::fs::symlink(dir.join("tmp"), &linked).unwrap();
        cases.push((
            linked.join("reel.mp4"),
            None,
            format!("{} is a symbolic link", linked.display()),
        ));
    }
    let mut mcp = Mcp::start(dir);
    let files_before = listing(dir);
    for (output, variations, want) in cases {
        let mut args = json!({"prompt": "anything", "output": output});
        if let Some(n) = variations {
            args["variations"] = json!(n);
        }
        let err = mcp.call("create_reel", args).unwrap_err();
        assert!(err.contains(&want), "{output:?}: want {want:?}: {err}");
        assert_eq!(listing(dir), files_before, "{output:?}");
    }
    assert!(listing(&lib).is_empty());
    drop(mcp);
    assert_no_model_touched(dir);
}

#[test]
fn owned_outputs_rerender_and_reexport_repeatedly() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let project = two_photo_project(dir);
    let id = saved(&project)["id"].as_str().unwrap().to_string();
    let tag = format!("eidetic-project:{id}");
    let mut mcp = Mcp::start(dir);
    let round = |mcp: &mut Mcp| {
        for (tool, args, name) in write_calls(&project) {
            mcp.call(tool, args.clone())
                .unwrap_or_else(|e| panic!("{tool} {args}: {e}"));
            assert!(dir.join(name).is_file(), "{name}");
        }
        assert_eq!(comment_tag(&dir.join("reel.mp4")), tag);
        assert_eq!(comment_tag(&dir.join("reel.preview.mp4")), tag);
        let otio: Value =
            serde_json::from_slice(&std::fs::read(dir.join("reel.otio")).unwrap()).unwrap();
        assert_eq!(otio["metadata"]["eidetic_project"], json!(id));
        assert_eq!(write_litter(dir), Vec::<String>::new());
    };
    round(&mut mcp);
    round(&mut mcp);
    let out = mcp
        .call(
            "edit_reel",
            json!({"project": project.to_str().unwrap(),
                   "ops": [{"op": "retime", "slot": 1, "secs": 0.9}]}),
        )
        .unwrap();
    assert!(out.get("adopted").is_none(), "{out}");
    assert_eq!(saved(&project)["id"], json!(id), "an edit keeps the id");
    round(&mut mcp);
}

#[test]
fn legacy_outputs_are_reclaimed_by_adoption_and_a_cli_re_render() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let project = two_photo_project(dir);
    let arg = project.to_str().unwrap();
    // As an earlier version left it: no id in the project, and an untagged
    // render beside it.
    let mut legacy = saved(&project);
    legacy.as_object_mut().unwrap().remove("id");
    std::fs::write(&project, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
    let output = dir.join("reel.mp4");
    video_at(&output, None);
    let old_render = std::fs::read(&output).unwrap();
    let mut mcp = Mcp::start(dir);
    let render = |mcp: &mut Mcp| mcp.call("render", json!({"project": arg, "preview": false}));

    let err = render(&mut mcp).unwrap_err();
    assert!(err.contains("has no project id"), "{err}");
    assert!(err.contains("edit_reel"), "{err}");

    // Adoption: an empty batch records an id and changes nothing else.
    let out = mcp
        .call("edit_reel", json!({"project": arg, "ops": []}))
        .unwrap();
    assert_eq!(out["adopted"], json!(true));
    let id = saved(&project)["id"].as_str().unwrap().to_string();
    assert_eq!(assets(&saved(&project)["slots"]), assets(&legacy["slots"]));

    // The old render still cannot be proved to be this project's.
    let err = render(&mut mcp).unwrap_err();
    assert!(
        err.contains("was not written by Eidetic for this project"),
        "{err}"
    );
    assert!(err.contains(&format!("eidetic reel edit {arg}")), "{err}");
    assert_eq!(std::fs::read(&output).unwrap(), old_render);

    // The operator's CLI re-renders it as before, and marks it.
    let reel_edit = |extra: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
        cmd.args(["reel", "edit"]).arg(&project).args(extra);
        hermetic(&mut cmd, dir);
        let cli = cmd.output().expect("run eidetic reel edit");
        assert!(
            cli.status.success(),
            "{}",
            String::from_utf8_lossy(&cli.stderr)
        );
    };
    reel_edit(&[]);
    assert_eq!(comment_tag(&output), format!("eidetic-project:{id}"));

    // From here on the agent re-renders it like any planned project.
    render(&mut mcp).unwrap();
    assert_eq!(comment_tag(&output), format!("eidetic-project:{id}"));

    // An export from before exports were marked: refused, until the
    // re-export the refusal names marks it as this project's.
    let otio = dir.join("reel.otio");
    let old_export = json!({"OTIO_SCHEMA": "Timeline.1", "metadata": {}}).to_string();
    std::fs::write(&otio, &old_export).unwrap();
    let export = |mcp: &mut Mcp| mcp.call("export_otio", json!({"project": arg}));
    let err = export(&mut mcp).unwrap_err();
    let remedy = format!("eidetic reel edit {arg} --export otio --dry-run");
    assert!(err.contains(&remedy), "{err}");
    assert_eq!(std::fs::read_to_string(&otio).unwrap(), old_export);
    reel_edit(&["--export", "otio", "--dry-run"]);
    let exported: Value = serde_json::from_slice(&std::fs::read(&otio).unwrap()).unwrap();
    assert_eq!(exported["metadata"]["eidetic_project"], json!(id));
    assert_eq!(saved(&project)["id"], json!(id));
    export(&mut mcp).unwrap();
}

#[test]
fn reel_edit_cli_still_overwrites_its_own_untagged_output() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let project = two_photo_project(dir);
    let output = dir.join("reel.mp4");
    std::fs::write(&output, b"an earlier render").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
    cmd.args(["reel", "edit"])
        .arg(&project)
        .args(["--export", "otio"]);
    hermetic(&mut cmd, dir);
    let out = cmd.output().expect("run eidetic reel edit");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(size_of(&output), (160, 90));
    assert!(dir.join("reel.otio").is_file());
}

// -- recipes ----------------------------------------------------------------

fn repo_recipe(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../recipes")
        .join(name)
}

/// `reel check-recipe` validates every starter recipe and lists every
/// problem of a broken one by its path, touching no model and no library;
/// `reel --recipe` refuses a broken recipe the same way before planning.
#[test]
fn check_recipe_cli_validates_without_a_model_or_library() {
    let home = scratch();
    let dir = home.path();
    let run = |args: &[&std::ffi::OsStr]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
        cmd.args(args);
        hermetic(&mut cmd, dir);
        cmd.output().expect("run eidetic")
    };
    for entry in std::fs::read_dir(repo_recipe("")).unwrap() {
        let path = entry.unwrap().path();
        let out = run(&["reel".as_ref(), "check-recipe".as_ref(), path.as_os_str()]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(stdout.contains("valid recipe"), "{stdout}");
        // Only the postcard says its orientation, and the line shows it.
        if path.file_name().is_some_and(|f| f == "postcard.json") {
            assert!(stdout.contains("(format 2, portrait)"), "{stdout}");
            assert!(
                stdout.contains("[effect text-behind-subject, else subject-pop (blur)]"),
                "{stdout}"
            );
        } else {
            for o in [", portrait)", ", landscape)"] {
                assert!(!stdout.contains(o), "{}: {stdout}", path.display());
            }
        }
    }

    let bad = dir.join("bad.json");
    std::fs::write(
        &bad,
        serde_json::to_vec(&json!({
            "recipe": 1,
            "name": "Bad",
            "sections": [
                {"role": "drop", "queries": ["{who} jumping"], "kind": "photo", "motion": "prefer"},
                {"role": "drop", "queries": ["more"]}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let out = run(&["reel".as_ref(), "check-recipe".as_ref(), bad.as_os_str()]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    for want in [
        "sections[0].queries[0]: uses {who}",
        "sections[0].motion: prefers motion but takes photos only",
        "sections[1].role: a second Drop section",
    ] {
        assert!(stderr.contains(want), "missing {want:?}: {stderr}");
    }
    let out = run(&[
        "reel".as_ref(),
        "--recipe".as_ref(),
        bad.as_os_str(),
        "-o".as_ref(),
        dir.join("x.mp4").as_os_str(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not a valid recipe"));
    // Parameters without a recipe would silently vanish: refused.
    let out = run(&[
        "reel".as_ref(),
        "a prompt".as_ref(),
        "--param".as_ref(),
        "place=x".as_ref(),
        "--dry-run".as_ref(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("pass --recipe"));
    let out = run(&[
        "reel".as_ref(),
        "--recipe".as_ref(),
        repo_recipe("squad.json").as_os_str(),
        "--duration".as_ref(),
        "inf".as_ref(),
        "--dry-run".as_ref(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--duration"));
    // A prompt and a recipe together are refused by the parser.
    let out = run(&[
        "reel".as_ref(),
        "a prompt".as_ref(),
        "--recipe".as_ref(),
        repo_recipe("squad.json").as_os_str(),
    ]);
    assert!(!out.status.success());
    assert_no_model_touched(dir);
    assert!(!dir.join("eidetic.db").exists(), "the library was opened");
}

/// Over MCP: validate_recipe reports a valid recipe's filled-in queries
/// (inline or by path) and every problem of a broken one as data, and
/// create_reel refuses a broken recipe, a missing parameter, or a prompt
/// with a recipe before any model loads or any file is claimed.
#[test]
fn validate_recipe_and_create_reel_take_recipes_over_mcp() {
    let home = scratch();
    let dir = home.path();
    let mut mcp = Mcp::start(dir);
    assert!(tool_names(&mut mcp).contains(&"validate_recipe".to_string()));

    let inline = json!({
        "recipe": 1,
        "name": "Trip",
        "params": {"place": {"description": "where"}},
        "sections": [{"role": "opening", "queries": ["a wide view of {place}"]}]
    });
    let out = mcp
        .call(
            "validate_recipe",
            json!({"recipe": inline, "params": {"place": "Rishikesh"}}),
        )
        .unwrap();
    assert_eq!(out["valid"], json!(true), "{out}");
    assert_eq!(
        out["sections"][0]["queries"][0],
        json!("a wide view of Rishikesh")
    );
    // Valid, but planning it needs the parameter.
    let out = mcp
        .call("validate_recipe", json!({"recipe": inline}))
        .unwrap();
    assert_eq!(out["valid"], json!(true));
    assert!(out["needs"].as_str().unwrap().contains("place"), "{out}");
    assert_eq!(out["orientation"], json!(null), "{out}");
    let mut portrait = inline.clone();
    portrait["orientation"] = json!("portrait");
    let out = mcp
        .call("validate_recipe", json!({"recipe": portrait}))
        .unwrap();
    assert!(out["needs"].is_string(), "{out}");
    assert_eq!(out["orientation"], json!("portrait"), "{out}");

    let path = repo_recipe("trip-montage.json");
    let out = mcp
        .call("validate_recipe", json!({"recipe": path}))
        .unwrap();
    assert_eq!(out["valid"], json!(true), "{out}");
    assert_eq!(out["sections"].as_array().unwrap().len(), 4);

    // A format 2 recipe reports each section's effect, and its orientation.
    let path = repo_recipe("postcard.json");
    let out = mcp
        .call("validate_recipe", json!({"recipe": path}))
        .unwrap();
    assert_eq!(out["valid"], json!(true), "{out}");
    assert_eq!(out["orientation"], json!("portrait"), "{out}");
    let effects: Vec<&serde_json::Value> = out["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["effect"])
        .collect();
    assert_eq!(
        effects,
        [
            &json!(["text-behind-subject", "subject-pop (blur)"]),
            &json!("punch-in"),
            &json!("shape-split"),
            &json!("punch-in")
        ],
        "{out}"
    );

    let out = mcp
        .call(
            "validate_recipe",
            json!({"recipe": {"recipe": 1, "name": "x", "sections": [], "macro": true}}),
        )
        .unwrap();
    assert_eq!(out["valid"], json!(false));
    assert!(
        out["errors"][0]
            .as_str()
            .unwrap()
            .contains("unknown field `macro`"),
        "{out}"
    );
    let out = mcp
        .call(
            "validate_recipe",
            json!({"recipe": {"recipe": 7, "name": "x", "sections": []}}),
        )
        .unwrap();
    assert!(
        out["errors"][0].as_str().unwrap().contains("version 7"),
        "{out}"
    );

    let output = dir.join("trip.mp4");
    for (args, want) in [
        (
            json!({"recipe": {"recipe": 1, "name": "x", "sections": []}, "output": output}),
            "sections: one to 4",
        ),
        (
            json!({"recipe": inline, "output": output}),
            "needs a value for \"place\"",
        ),
        (
            json!({"prompt": "rafting", "recipe": inline, "params": {"place": "x"}, "output": output}),
            "not both",
        ),
        (
            json!({"params": {"place": "x"}, "output": output}),
            "pass a recipe",
        ),
    ] {
        let err = mcp.call("create_reel", args.clone()).unwrap_err();
        assert!(err.contains(want), "{args}: {err}");
    }
    assert!(!output.exists());
    assert!(!dir.join("trip.eidetic.json").exists());
    assert_no_model_touched(dir);
}

/// Mean volume (dB) of `secs` of a file's audio from `from`, by ffmpeg's
/// volumedetect.
fn mean_volume(path: &Path, from: f64, secs: f64) -> f64 {
    let out = std::process::Command::new(eidetic_ingest::video::ffmpeg().unwrap())
        .args([
            "-v",
            "info",
            "-ss",
            &from.to_string(),
            "-t",
            &secs.to_string(),
            "-i",
        ])
        .arg(path)
        .args(["-af", "volumedetect", "-f", "null", "-"])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    let line = log
        .lines()
        .find(|l| l.contains("mean_volume:"))
        .unwrap_or_else(|| panic!("no volumedetect output: {log}"));
    line.split("mean_volume:")
        .nth(1)
        .unwrap()
        .trim()
        .trim_end_matches(" dB")
        .parse()
        .unwrap()
}

/// A project whose music starts mid-track renders, and measures, that part
/// of the track: a track silent for its first 3 s and a tone after, started
/// at 3 s, is the tone brought to -14 LUFS from the reel's first moment;
/// started at the top it is silence, left as is.
#[test]
fn a_reel_whose_music_starts_mid_track_renders_from_there() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let arg = |p: &Path| p.to_str().unwrap().to_string();
    let still = dir.join("still.png");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=blue:s=64x36",
        "-frames:v",
        "1",
        &arg(&still),
    ]);
    let track = dir.join("track.wav");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=44100:cl=mono:d=3",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=44100:duration=5",
        "-filter_complex",
        "[0][1]concat=n=2:v=0:a=1",
        &arg(&track),
    ]);
    let project = write_project(dir, (64, 36), "cover", &[photo(&still, 2.0)]);
    let mut v = saved(&project);
    v["audio"] = json!(track);
    let mut mcp = Mcp::start(dir);
    let output = dir.join("reel.mp4");
    let mut render_at = |mcp: &mut Mcp, start: f64| {
        v["audio_start"] = json!(start);
        std::fs::write(&project, serde_json::to_vec(&v).unwrap()).unwrap();
        let out = mcp
            .call("render", json!({"project": arg(&project)}))
            .unwrap();
        (mean_volume(&output, 0.2, 1.0), out["notes"].to_string())
    };
    let (mid, notes) = render_at(&mut mcp, 3.0);
    assert!(
        mid > -30.0,
        "started at 3 s the reel opens on the tone: {mid} dB"
    );
    // The tone sits near -22 LUFS: measured from the top instead, the span
    // would read silent and stay there.
    let (i, ..) = loudness(&output);
    assert!((-15.0..=-13.0).contains(&i), "started at 3 s: {i} LUFS");
    assert!(
        notes.contains("music track.wav: ") && notes.contains("normalised ("),
        "{notes}"
    );
    let (top, notes) = render_at(&mut mcp, 0.0);
    assert!(
        top < -60.0,
        "started at the top it opens on silence: {top} dB"
    );
    assert!(
        notes.contains("silent over the reel's span; left as is"),
        "{notes}"
    );
    // A negative start is refused when the project loads; a start past
    // the track's end (ffmpeg would write a reel with no audio at all and
    // succeed) is refused when it renders. Neither replaces the reel.
    let before = std::fs::read(&output).unwrap();
    v["audio_start"] = json!(-1.0);
    std::fs::write(&project, serde_json::to_vec(&v).unwrap()).unwrap();
    let err = mcp
        .call("render", json!({"project": arg(&project)}))
        .unwrap_err();
    assert!(err.contains("music starts at"), "{err}");
    v["audio_start"] = json!(9.0);
    std::fs::write(&project, serde_json::to_vec(&v).unwrap()).unwrap();
    let err = mcp
        .call("render", json!({"project": arg(&project)}))
        .unwrap_err();
    assert!(err.contains("which is only 8.0s long"), "{err}");
    assert_eq!(std::fs::read(&output).unwrap(), before);
}

/// Integrated loudness (LUFS), true peak (dBTP) and loudness range (LU)
/// of a file's audio, from ffmpeg's ebur128 summary.
fn loudness(path: &Path) -> (f64, f64, f64) {
    let out = Command::new(eidetic_ingest::video::ffmpeg().unwrap())
        .args(["-hide_banner", "-nostats", "-v", "info", "-i"])
        .arg(path)
        .args(["-map", "0:a", "-af", "ebur128=peak=true", "-f", "null", "-"])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    let summary = log
        .rsplit_once("Summary:")
        .unwrap_or_else(|| panic!("no ebur128 summary for {}: {log}", path.display()))
        .1;
    let value = |key: &str| -> f64 {
        summary
            .lines()
            .find_map(|l| l.trim().strip_prefix(key))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("no {key} in the ebur128 summary: {summary}"))
    };
    (value("I:"), value("Peak:"), value("LRA:"))
}

/// `source` (mono, 44.1 kHz) through `af`, as a stereo 16-bit wav,
/// `dir/<name>.wav`.
fn synthetic_track(dir: &Path, name: &str, source: &str, af: &str) -> PathBuf {
    let path = dir.join(format!("{name}.wav"));
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        source,
        "-af",
        &format!("{af},pan=stereo|c0=c0|c1=c0"),
        "-c:a",
        "pcm_s16le",
        path.to_str().unwrap(),
    ]);
    path
}

/// A track mastered loud: pink noise pushed 3 dB into clipping, about
/// -9 LUFS with its true peak over 0 dBTP. One linear gain brings it to
/// -14 LUFS under the true-peak ceiling.
fn loud_track(dir: &Path) -> PathBuf {
    let track = synthetic_track(
        dir,
        "loud",
        "anoisesrc=d=20:c=pink:r=44100:a=1:seed=7",
        "volume=3dB",
    );
    let (i, tp, lra) = loudness(&track);
    assert!((-10.0..=-8.0).contains(&i), "loud fixture at {i} LUFS");
    assert!(tp >= -1.0, "loud fixture peaks at {tp} dBTP");
    assert!(
        tp - i <= 12.0 && lra > 0.0,
        "loud fixture: {tp} dBTP, LRA {lra}"
    );
    track
}

/// A quiet track: pink noise at about -35 LUFS with a -12 dBFS click every
/// 2 s. The gain that would bring it to -14 LUFS puts the clicks over the
/// true-peak ceiling, so loudnorm has to ride the gain.
fn quiet_track(dir: &Path) -> PathBuf {
    let track = synthetic_track(
        dir,
        "quiet",
        "anoisesrc=d=20:c=pink:r=44100:a=0.07:seed=7[n];\
         aevalsrc=0.25*eq(mod(n\\,88200)\\,0):s=44100:d=20[c];\
         [n][c]amix=inputs=2:normalize=0[out0]",
        "anull",
    );
    let (i, tp, _) = loudness(&track);
    assert!((-37.0..=-33.0).contains(&i), "quiet fixture at {i} LUFS");
    assert!(tp - i > 14.0, "quiet fixture: {tp} dBTP at {i} LUFS");
    track
}

/// The length of [`music_project`]'s reel (s).
const MUSIC_REEL_SECS: f64 = 15.0;

/// Five 3 s photo slots, a reel of [`MUSIC_REEL_SECS`].
fn music_project(dir: &Path) -> PathBuf {
    let still = dir.join("still.png");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=blue:s=64x36",
        "-frames:v",
        "1",
        still.to_str().unwrap(),
    ]);
    let slots: Vec<SlotSpec> = (0..5).map(|_| photo(&still, 3.0)).collect();
    write_project(dir, (64, 36), "cover", &slots)
}

/// Set `project`'s music to `track` from its top (none with `None`) and
/// run `eidetic reel edit --engine ffmpeg` on it.
fn render_with_music(dir: &Path, project: &Path, track: Option<&Path>) -> std::process::Output {
    let mut v = saved(project);
    v["audio"] = json!(track);
    v["audio_start"] = json!(0.0);
    std::fs::write(project, serde_json::to_vec(&v).unwrap()).unwrap();
    eidetic(
        dir,
        &[
            "reel",
            "edit",
            project.to_str().unwrap(),
            "--engine",
            "ffmpeg",
        ],
    )
}

/// A loud master and a quiet, peaky track both come out at -14 LUFS under
/// -1 dBTP, at 48 kHz, with the tail fade intact; the render says what it
/// measured and which mode ran.
#[test]
fn music_is_normalised_to_minus_14_lufs_and_keeps_its_tail_fade() {
    if eidetic_ingest::video::ffmpeg().is_none() || eidetic_ingest::video::ffprobe().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let project = music_project(dir);
    let output = dir.join("reel.mp4");
    for (track, mode) in [(loud_track(dir), "linear"), (quiet_track(dir), "dynamic")] {
        let name = track.file_name().unwrap().to_string_lossy().into_owned();
        let (before, ..) = loudness(&track);
        let out = render_with_music(dir, &project, Some(&track));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{name}: {stderr}");

        let (i, tp, _) = loudness(&output);
        assert!((-15.0..=-13.0).contains(&i), "{name}: {i} LUFS");
        assert!(tp <= -1.0, "{name}: true peak {tp} dBTP");
        assert_eq!(stream_field(&output, "a", "sample_rate"), "48000", "{name}");

        // The note reports the level before, over the reel's span.
        let line = stderr
            .lines()
            .find(|l| l.starts_with(&format!("note: music {name}: ")))
            .unwrap_or_else(|| panic!("no loudness note: {stderr}"));
        let measured: f64 = line
            .split_whitespace()
            .nth(3)
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("no level in {line:?}"));
        assert!((measured - before).abs() <= 1.5, "{line} (file: {before})");
        assert!(line.contains("dBTP true peak"), "{line}");
        assert!(line.contains(&format!("normalised ({mode})")), "{line}");

        // The last 0.1 s of the 1 s linear fade-out ramps down from a
        // tenth of full amplitude (about -25 dB) against the middle of the
        // reel; normalising must not lift it.
        let middle = mean_volume(&output, MUSIC_REEL_SECS / 2.0, 1.0);
        let tail = mean_volume(&output, MUSIC_REEL_SECS - 0.1, 0.1);
        assert!(
            middle - tail >= 20.0,
            "{name}: tail {tail} dB against {middle} dB"
        );
        // Over its last 0.2 s the same ramp's RMS is 0.2/sqrt(3) of full
        // amplitude, -18.75 dB: the most that fade gives over that window.
        let tail = mean_volume(&output, MUSIC_REEL_SECS - 0.2, 0.2);
        assert!(
            middle - tail >= 18.0,
            "{name}: last 0.2 s at {tail} dB against {middle} dB"
        );
    }
}

/// A span at hiss level (about -60 LUFS) is not boosted 46 dB to -14: it
/// stays at its own level, and the render says so.
#[test]
fn a_near_silent_span_is_left_at_its_level() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let project = music_project(dir);
    let hiss = synthetic_track(
        dir,
        "hiss",
        "anoisesrc=d=20:c=pink:r=44100:a=0.004:seed=7",
        "anull",
    );
    let (before, ..) = loudness(&hiss);
    assert!((-64.0..=-56.0).contains(&before), "hiss at {before} LUFS");
    let out = render_with_music(dir, &project, Some(&hiss));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("music hiss.wav: ") && stderr.contains("left as is"),
        "{stderr}"
    );
    let (after, ..) = loudness(&dir.join("reel.mp4"));
    assert!((after - before).abs() <= 1.5, "{before} -> {after} LUFS");
}

#[test]
fn two_renders_of_one_project_carry_the_same_audio() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let project = music_project(dir);
    let track = loud_track(dir);
    let output = dir.join("reel.mp4");
    let first = dir.join("first.mp4");
    for _ in 0..2 {
        let out = render_with_music(dir, &project, Some(&track));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        if !first.exists() {
            std::fs::rename(&output, &first).unwrap();
        }
    }
    let md5 = audio_md5(&first);
    assert!(!md5.is_empty(), "no audio in {}", first.display());
    assert_eq!(audio_md5(&output), md5);
}

#[test]
fn a_reel_without_music_has_no_audio_stream_and_no_measurement() {
    if eidetic_ingest::video::ffmpeg().is_none() || eidetic_ingest::video::ffprobe().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let project = music_project(dir);
    let out = render_with_music(dir, &project, None);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(stream_field(&dir.join("reel.mp4"), "a", "index"), "");
    assert!(!stderr.contains("LUFS"), "{stderr}");
}

/// A track ffmpeg cannot decode fails the render at the measurement, naming
/// the track, and replaces nothing.
#[test]
fn an_undecodable_track_fails_the_render_naming_it() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let project = music_project(dir);
    let out = render_with_music(dir, &project, None);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let output = dir.join("reel.mp4");
    let before = bytes(&output);
    let broken = dir.join("broken.mp3");
    std::fs::write(&broken, b"this is not audio, whatever its name says").unwrap();
    let out = render_with_music(dir, &project, Some(&broken));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("could not measure the loudness of the music")
            && stderr.contains("broken.mp3"),
        "{stderr}"
    );
    assert_eq!(bytes(&output), before);
    assert_eq!(render_litter(dir), Vec::<String>::new());
    assert_eq!(render_dir_listing(dir), Vec::<String>::new());
}

/// `profile,pix_fmt` of a file's video stream, as ffprobe prints them.
fn video_format(path: &Path) -> String {
    let ffprobe = eidetic_ingest::video::ffprobe().unwrap();
    let out = std::process::Command::new(ffprobe)
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "stream=profile,pix_fmt", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Every render is 4:2:0 H.264 (High, yuv420p), whatever its sources and
/// joins: phones, Safari and upload pipelines refuse or mangle the 4:4:4
/// that full-range JPEG photos and some filters drift into if the encoder
/// is left to choose (found on the real dogfood reels, all High 4:4:4).
#[test]
fn every_render_is_yuv420p_whatever_the_sources_and_joins() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let arg = |p: &Path| p.to_str().unwrap().to_string();
    // A JPEG decodes as full-range yuvj; a phone-like clip is plain yuv420p.
    let jpeg = dir.join("photo.jpg");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=320x240",
        "-frames:v",
        "1",
        &arg(&jpeg),
    ]);
    let clip = dir.join("clip.mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=256x144:rate=30",
        "-t",
        "3",
        "-pix_fmt",
        "yuv420p",
        &arg(&clip),
    ]);
    let video = |transition_in: Value| SlotSpec {
        source: clip.clone(),
        kind: "video",
        start: 0.5,
        duration: 1.0,
        transition_in,
    };
    let scenic = |transition_in: Value| SlotSpec {
        kind: "photo_scenic",
        transition_in,
        ..photo(&jpeg, 1.0)
    };
    let mut mcp = Mcp::start(dir);
    for (name, frame, slots) in [
        (
            "cuts",
            "cover",
            vec![photo(&jpeg, 1.0), video(json!("cut"))],
        ),
        (
            "crossfades",
            "blur",
            vec![
                video(json!("cut")),
                scenic(json!({"crossfade": {"secs": 0.3}})),
                SlotSpec {
                    transition_in: json!({"whip": {"secs": 0.2}}),
                    ..photo(&jpeg, 1.0)
                },
            ],
        ),
    ] {
        let project = write_project(dir, (180, 320), frame, &slots);
        std::fs::remove_file(dir.join("reel.mp4")).ok();
        mcp.call("render", json!({"project": arg(&project)}))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let format = video_format(&dir.join("reel.mp4"));
        assert_eq!(format, "High,yuv420p", "{name}");
        // RGB-only grades (warm, cool, film) must not drift it to 4:4:4.
        for look in ["warm", "cool", "film", "mono", "vivid"] {
            let mut v = saved(&project);
            v["look"] = json!(look);
            std::fs::write(&project, serde_json::to_vec(&v).unwrap()).unwrap();
            mcp.call("render", json!({"project": arg(&project)}))
                .unwrap_or_else(|e| panic!("{name} {look}: {e}"));
            let format = video_format(&dir.join("reel.mp4"));
            assert_eq!(format, "High,yuv420p", "{name} {look}");
        }
    }
}

/// The look grades what the render reads, and the preview sheet shows it:
/// a pure red clip graded mono comes out grey, ungraded it stays red.
#[test]
fn the_look_grades_preview_tiles_like_the_render() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let arg = |p: &Path| p.to_str().unwrap().to_string();
    let lib = library(dir);
    let red = lib.join("red.mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=red:s=160x90:r=30:d=1",
        "-pix_fmt",
        "yuv420p",
        &arg(&red),
    ]);
    let project = write_project(
        dir,
        (320, 180),
        "pad",
        &[SlotSpec {
            source: red,
            kind: "video",
            start: 0.0,
            duration: 1.0,
            transition_in: json!("cut"),
        }],
    );
    let mut mcp = Mcp::start_with(dir, &["--allow-previews"]);
    let centre = |mcp: &mut Mcp| {
        let (_, img) = sheet(&mcp.call_raw("preview_sheet", json!({"project": arg(&project)})));
        let (x, y) = tile_origin(0);
        patch(&img, x + 160, y + 90)
    };
    assert!(is(centre(&mut mcp), RED));
    let out = mcp
        .call(
            "edit_reel",
            json!({"project": arg(&project), "ops": [{"op": "look", "look": "mono"}]}),
        )
        .unwrap();
    assert_eq!(out["look"], json!("mono"));
    let [r, g, b] = centre(&mut mcp);
    let spread = r.max(g).max(b) - r.min(g).min(b);
    assert!(spread < 12, "mono tile still coloured: {:?}", [r, g, b]);
}

/// An iPhone's default HDR (HLG, BT.2020, 10-bit) is tone-mapped to SDR
/// BT.709 in the render and its preview. Left as decoded it came out grey
/// and still tagged HLG, and a reel opening on it was tagged HLG throughout,
/// its SDR clips included (found on real iPhone 4K60 footage).
#[test]
fn hdr_video_is_tone_mapped_and_the_reel_is_tagged_sdr() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let arg = |p: &Path| p.to_str().unwrap().to_string();
    let lib = library(dir);
    let hlg = lib.join("hlg.mp4");
    // A green that, read as SDR, decodes to about (44, 147, 75); tone-mapped
    // from BT.2020 it is far more saturated, about (0, 149, 58).
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=0x30A050:s=160x90:r=30:d=2",
        "-vf",
        "setparams=color_trc=arib-std-b67:color_primaries=bt2020:colorspace=bt2020nc",
        "-pix_fmt",
        "yuv420p10le",
        &arg(&hlg),
    ]);
    let probe = eidetic_ingest::video::probe(&hlg).unwrap().unwrap();
    if eidetic_ingest::video::hdr_to_sdr(&probe).is_none() {
        eprintln!("skipping: ffmpeg has no zscale");
        return;
    }
    let sdr = lib.join("sdr.mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=160x90:rate=30:duration=2",
        "-pix_fmt",
        "yuv420p",
        &arg(&sdr),
    ]);
    let clip = |source: &Path| SlotSpec {
        source: source.to_path_buf(),
        kind: "video",
        start: 0.2,
        duration: 1.0,
        transition_in: json!("cut"),
    };
    let mut mcp = Mcp::start_with(dir, &["--allow-previews"]);
    // Cover keeps the picture plain; blur goes through split and overlay.
    for frame in ["cover", "blur"] {
        let project = write_project(dir, (180, 320), frame, &[clip(&hlg), clip(&sdr)]);
        std::fs::remove_file(dir.join("reel.mp4")).ok();
        mcp.call("render", json!({"project": arg(&project)}))
            .unwrap_or_else(|e| panic!("{frame}: {e}"));
        let reel = dir.join("reel.mp4");
        let ffprobe = eidetic_ingest::video::ffprobe().unwrap();
        let out = Command::new(ffprobe)
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(["-show_entries", "stream=color_transfer,color_primaries"])
            .args(["-of", "csv=p=0"])
            .arg(&reel)
            .output()
            .unwrap();
        let tags = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert!(
            !tags.contains("arib") && !tags.contains("bt2020"),
            "{frame}: {tags}"
        );
        assert_eq!(video_format(&reel), "High,yuv420p", "{frame}");
        // The middle of the first (HDR) slot, at the centre of the frame.
        let [r, g, _] = centre_pixel(&reel, 0.5);
        assert!(r < 25 && g > 110, "{frame}: not tone-mapped: r={r} g={g}");
    }
    // The preview sheet shows the tone map the render applies.
    let project = write_project(dir, (320, 180), "pad", &[clip(&hlg)]);
    let (_, img) = sheet(&mcp.call_raw("preview_sheet", json!({"project": arg(&project)})));
    let (x, y) = tile_origin(0);
    let [r, g, _] = patch(&img, x + 160, y + 90);
    assert!(
        r < 25 && g > 110,
        "preview tile not tone-mapped: r={r} g={g}"
    );
}

/// RGB of the centre pixel of `video`'s frame at `at` seconds.
fn centre_pixel(video: &Path, at: f64) -> [u8; 3] {
    let ffmpeg = eidetic_ingest::video::ffmpeg().unwrap();
    let out = Command::new(ffmpeg)
        .args(["-v", "error", "-ss", &format!("{at}")])
        .arg("-i")
        .arg(video)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "crop=2:2:(iw-2)/2:(ih-2)/2,format=rgb24",
        ])
        .args(["-f", "rawvideo", "-"])
        .output()
        .unwrap();
    assert!(
        out.stdout.len() >= 3,
        "no frame at {at}s of {}",
        video.display()
    );
    [out.stdout[0], out.stdout[1], out.stdout[2]]
}

// ---------------------------------------------------------------------------
// Render engines (--engine, the MCP render tool's engine parameter)
// ---------------------------------------------------------------------------

/// `eidetic <args>` in `home`'s hermetic environment.
fn eidetic(home: &Path, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
    cmd.args(args);
    hermetic(&mut cmd, home);
    cmd.output().expect("run eidetic")
}

fn bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// What a hermetic test's `<EIDETIC_CACHE_DIR>/render` holds (nothing when
/// it was never created).
fn render_dir_listing(home: &Path) -> Vec<String> {
    let work = home.join("eidetic-cache/render");
    if work.exists() {
        listing(&work)
    } else {
        Vec::new()
    }
}

#[test]
fn reel_edit_cli_takes_an_engine_and_hyperframes_needs_the_install() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let project = two_photo_project(dir);
    let p = project.to_str().unwrap();
    let output = dir.join("reel.mp4");

    // auto and ffmpeg render without any effects engine installed.
    for engine in ["auto", "ffmpeg"] {
        std::fs::remove_file(&output).ok();
        let out = eidetic(dir, &["reel", "edit", p, "--engine", engine]);
        assert!(
            out.status.success(),
            "{engine}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(size_of(&output), (160, 90), "{engine}");
        assert_eq!(video_format(&output), "High,yuv420p", "{engine}");
    }
    let (reel, saved_project) = (bytes(&output), bytes(&project));

    // hyperframes without the engine: refused before the edit is saved or
    // anything renders.
    let out = eidetic(
        dir,
        &[
            "reel",
            "edit",
            p,
            "--engine",
            "hyperframes",
            "--look",
            "mono",
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("eidetic engine install"), "{stderr}");
    assert_eq!(bytes(&output), reel);
    assert_eq!(bytes(&project), saved_project, "the edit was saved");
    assert_eq!(render_dir_listing(dir), Vec::<String>::new());
    assert_eq!(render_litter(dir), Vec::<String>::new());

    // A dry run never renders, so it needs no engine.
    let out = eidetic(
        dir,
        &["reel", "edit", p, "--engine", "hyperframes", "--dry-run"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = eidetic(dir, &["reel", "edit", p, "--engine", "bogus"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("auto, ffmpeg, hyperframes"), "{stderr}");
    assert_eq!(bytes(&output), reel);
}

#[test]
fn reel_cli_checks_the_engine_before_planning() {
    let home = scratch();
    let dir = home.path();
    let output = dir.join("r.mp4");
    let out = eidetic(
        dir,
        &[
            "reel",
            "a beach",
            "--engine",
            "hyperframes",
            "-o",
            output.to_str().unwrap(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("eidetic engine install"), "{stderr}");
    assert!(!output.exists());
    assert_no_model_touched(dir);

    let out = eidetic(dir, &["reel", "a beach", "--engine", "bogus"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("auto, ffmpeg, hyperframes"), "{stderr}");
    assert_no_model_touched(dir);
}

#[test]
fn render_tool_takes_an_engine_and_reports_it() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let project = two_photo_project(dir);
    let output = dir.join("reel.mp4");
    let mut mcp = Mcp::start(dir);

    let tools = mcp.request("tools/list", json!({}));
    let render_tool = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "render")
        .unwrap()
        .clone();
    let description = render_tool["description"].as_str().unwrap();
    assert!(description.contains("engine"), "{description}");
    assert!(
        description.contains("eidetic engine install"),
        "{description}"
    );
    let schema = render_tool["inputSchema"].to_string();
    assert!(schema.contains("hyperframes"), "{schema}");

    let render = |mcp: &mut Mcp, engine: Option<&str>| {
        let mut args = json!({"project": project.to_str().unwrap()});
        if let Some(engine) = engine {
            args["engine"] = json!(engine);
        }
        mcp.call("render", args)
    };
    for (engine, reported) in [
        (None, "auto"),
        (Some("auto"), "auto"),
        (Some("ffmpeg"), "ffmpeg"),
    ] {
        let out = render(&mut mcp, engine).unwrap();
        assert_eq!(out["engine"], json!(reported), "{engine:?}");
        assert_eq!(out["rendered_with"], json!("ffmpeg"), "{engine:?}");
        assert_eq!(size_of(&output), (160, 90));
    }
    let reel = bytes(&output);

    let err = render(&mut mcp, Some("hyperframes")).unwrap_err();
    assert!(err.contains("eidetic engine install"), "{err}");
    assert_eq!(bytes(&output), reel, "a refused render replaced the reel");
    assert_eq!(render_litter(dir), Vec::<String>::new());
    assert_eq!(render_dir_listing(dir), Vec::<String>::new());
}

/// The composition a failed effects render kept, as its error names it.
fn kept_composition(err: &str) -> PathBuf {
    err.split_once("kept at ")
        .and_then(|(_, rest)| rest.split_once(" (safe to delete"))
        .map(|(path, _)| PathBuf::from(path))
        .unwrap_or_else(|| panic!("no composition named in: {err}"))
}

/// An "installed" engine in a hermetic home whose CLI is the ES module
/// `entry_js`: what `eidetic engine install` leaves, as far as the render
/// can tell.
fn stub_engine(home: &Path, entry_js: &str) {
    let pkg = home.join(format!(
        "eidetic-cache/engine/hyperframes-{}",
        eidetic_render::engine::HYPERFRAMES_VERSION
    ));
    let bin = pkg.join("node_modules/hyperframes/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("hyperframes.mjs"), entry_js).unwrap();
    std::fs::write(
        pkg.join("package-lock.json"),
        include_str!("../../eidetic-render/engine/package-lock.json"),
    )
    .unwrap();
    std::fs::write(
        pkg.join(".eidetic-installed"),
        eidetic_render::engine::HYPERFRAMES_VERSION,
    )
    .unwrap();
}

#[test]
fn a_failed_effects_render_keeps_the_reel_and_names_its_composition() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let project = two_photo_project(dir);
    let output = dir.join("reel.mp4");
    let mut mcp = Mcp::start(dir);
    let render = |mcp: &mut Mcp| {
        mcp.call(
            "render",
            json!({"project": project.to_str().unwrap(), "engine": "hyperframes"}),
        )
    };
    mcp.call("render", json!({"project": project.to_str().unwrap()}))
        .unwrap();
    let reel = bytes(&output);
    stub_engine(dir, "process.exit(3);\n");

    let err = render(&mut mcp).unwrap_err();
    assert!(!err.contains("not installed"), "{err}");
    let kept = kept_composition(&err);
    assert!(kept.join("index.html").is_file(), "{err}");
    assert_eq!(listing(&kept.join("assets")), ["000.mov", "001.mov"]);
    assert_eq!(bytes(&output), reel, "a failed render replaced the reel");
    assert_eq!(render_litter(dir), Vec::<String>::new());
    let comp = kept.file_name().unwrap().to_string_lossy().into_owned();
    assert!(comp.starts_with("comp-"), "{comp}");
    assert_eq!(
        render_dir_listing(dir),
        [comp],
        "only the composition is kept"
    );
    std::fs::remove_dir_all(&kept).unwrap();

    // A transition longer than the shot it enters would overlap the next
    // joint: refused before anything is encoded, naming the ffmpeg engine.
    // The first photo is gone, so encoding first would fail on segment 1.
    let mut v = saved(&project);
    v["slots"][1]["transition_in"] = json!({"crossfade": {"secs": 0.8}});
    v["slots"][0]["source"] = json!(dir.join("gone.png"));
    std::fs::write(&project, serde_json::to_vec(&v).unwrap()).unwrap();
    let err = render(&mut mcp).unwrap_err();
    assert!(err.contains("joint into segment 2"), "{err}");
    assert!(err.contains("--engine ffmpeg"), "{err}");
    assert!(err.contains(r#"engine: "ffmpeg""#), "{err}");
    assert_eq!(bytes(&output), reel);
    assert_eq!(render_litter(dir), Vec::<String>::new());
    assert_eq!(render_dir_listing(dir), Vec::<String>::new());
}

/// An effects render with music hands the engine each slot of a
/// shape-split held until a later group has opened over it, and leaves the
/// tail fade to the composition rather than the last segment. The failing
/// stub keeps the composition to read.
#[test]
fn an_effects_render_holds_each_covered_slot_and_fades_in_the_composition() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let clips = solid_clips(dir);
    // Five 1 s slots, the last one red.
    let slots: Vec<SlotSpec> = (0..5)
        .map(|i| clip_slot(&clips[i % 4], 1.0, json!("cut")))
        .collect();
    let project = write_project(dir, (320, 180), "pad", &slots);
    let track = dir.join("track.wav");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=44100:duration=6",
        track.to_str().unwrap(),
    ]);
    let mut v = saved(&project);
    v["version"] = json!(4);
    v["audio"] = json!(track);
    v["effects"] = json!([{"effect": "shape-split", "version": 1, "first": 2, "last": 5,
                           "params": {"shapes": ["wedge", "slice", "slice"]}}]);
    std::fs::write(&project, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    stub_engine(dir, "process.exit(3);\n");

    let mut mcp = Mcp::start(dir);
    let err = mcp
        .call(
            "render",
            json!({"project": project.to_str().unwrap(), "engine": "hyperframes"}),
        )
        .unwrap_err();
    let kept = kept_composition(&err);
    let html = std::fs::read_to_string(kept.join("index.html")).unwrap();
    let durations: Vec<&str> = html
        .match_indices("data-duration=\"")
        .map(|(at, m)| {
            let rest = &html[at + m.len()..];
            &rest[..rest.find('"').unwrap()]
        })
        .collect();
    // The reel, then each video: the base until the wedge's slot ends, the
    // wedge until the slices' end, the slices to the reel's end.
    assert_eq!(durations, ["5", "1", "2", "3", "2", "1"], "{html}");
    assert!(html.contains("<div id=\"tail\""), "{html}");
    // The last segment is not faded: its last frame is still red.
    let last = pixel_at_frame(&kept.join("assets/004.mov"), 29, 160, 90);
    assert!(near(last, RGB_RED, 12), "the last segment ends at {last:?}");
    std::fs::remove_dir_all(&kept).unwrap();
}

/// A punch-in render hands the engine the hits of the project's stored
/// grid as is (already on the reel's timeline, the music starting 1.1 s
/// into the track), and one without a grid is refused before any segment
/// is encoded. The failing stub keeps the composition to read.
#[test]
fn a_punch_in_render_zooms_on_the_stored_grid_and_needs_one() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let clips = solid_clips(dir);
    let slots: Vec<SlotSpec> = (0..4)
        .map(|i| clip_slot(&clips[i], 1.0, json!("cut")))
        .collect();
    let project = write_project(dir, (320, 180), "pad", &slots);
    let track = dir.join("track.wav");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=44100:duration=8",
        track.to_str().unwrap(),
    ]);
    let mut v = saved(&project);
    v["version"] = json!(7);
    v["audio"] = json!(track);
    v["audio_start"] = json!(1.1);
    v["grid"] = json!({"bpm": 120.0, "beats": [0.25, 0.75, 1.25, 1.75, 2.25, 2.75, 3.25, 3.75],
                       "downbeats": [], "high_energy": []});
    v["effects"] = json!([{"effect": "punch-in", "version": 1, "first": 2, "last": 3,
                           "params": {"every": 1}}]);
    std::fs::write(&project, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    stub_engine(dir, "process.exit(3);\n");

    let mut mcp = Mcp::start(dir);
    let render = |mcp: &mut Mcp| {
        mcp.call(
            "render",
            json!({"project": project.to_str().unwrap(), "engine": "hyperframes"}),
        )
        .unwrap_err()
    };
    let err = render(&mut mcp);
    let kept = kept_composition(&err);
    let html = std::fs::read_to_string(kept.join("index.html")).unwrap();
    let at = html.find("const FX=").expect("no FX in the page") + "const FX=".len();
    let end = at + html[at..].find(";\nconst FXS=").unwrap();
    let fx: Value = serde_json::from_str(&html[at..end]).unwrap();
    let hits: Vec<&Value> = fx[0]["slots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["hits"])
        .collect();
    // Slots 2 and 3 play at reel 1-2 s and 2-3 s: every beat after each cut.
    assert_eq!(hits, [&json!([1.25, 1.75]), &json!([2.25, 2.75])], "{html}");
    std::fs::remove_dir_all(&kept).unwrap();

    v["grid"] = Value::Null;
    std::fs::write(&project, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    let err = render(&mut mcp);
    assert!(err.contains("this reel has no beat grid"), "{err}");
    assert_eq!(render_dir_listing(dir), Vec::<String>::new());
}

#[cfg(unix)]
#[test]
fn ctrl_c_kills_an_effects_render_and_publishes_nothing() {
    use std::time::{Duration, Instant};
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    if Command::new("node").arg("--version").output().is_err() {
        eprintln!("skipping: node not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let project = two_photo_project(dir);
    let p = project.to_str().unwrap();
    let output = dir.join("reel.mp4");
    let out = eidetic(dir, &["reel", "edit", p, "--engine", "ffmpeg"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reel = bytes(&output);

    // An engine that records its pid once it runs, then never finishes.
    let started = dir.join("engine-started");
    let writing = dir.join("engine-started.tmp");
    stub_engine(
        dir,
        &format!(
            "import {{ renameSync, writeFileSync }} from 'node:fs';\n\
             writeFileSync({writing}, String(process.pid));\n\
             renameSync({writing}, {started});\n\
             setInterval(() => {{}}, 1000);\n",
            writing = json!(writing),
            started = json!(started),
        ),
    );
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
    cmd.args(["reel", "edit", p, "--engine", "hyperframes"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    hermetic(&mut cmd, dir);
    let mut child = cmd.spawn().expect("run eidetic");
    fn give_up(mut child: Child, why: &str) -> ! {
        child.kill().ok();
        let out = child.wait_with_output().unwrap();
        panic!("{why}: {}", String::from_utf8_lossy(&out.stderr));
    }

    let deadline = Instant::now() + Duration::from_secs(120);
    let engine_pid = loop {
        if let Ok(pid) = std::fs::read_to_string(&started) {
            break pid.trim().to_string();
        }
        if Instant::now() > deadline || child.try_wait().unwrap().is_some() {
            give_up(child, "the stub engine never started");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let sent = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success(), "kill -INT failed");
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            give_up(child, "eidetic kept running after Ctrl-C");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("interrupted (Ctrl-C)"), "{stderr}");
    assert_eq!(
        bytes(&output),
        reel,
        "an interrupted render replaced the reel"
    );
    assert_eq!(render_litter(dir), Vec::<String>::new());

    // The engine leads its own process group, out of the signal's reach:
    // it must have been killed for the render, not left running.
    let alive = || {
        Command::new("kill")
            .args(["-0", &engine_pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !alive(),
        "the engine (pid {engine_pid}) outlived the render"
    );
}

// -- the two engines side by side (needs an installed effects engine) --------

/// The installed engine dir `EIDETIC_TEST_ENGINE_DIR` names (an
/// `eidetic engine install`'s `<EIDETIC_CACHE_DIR>/engine`, outside the
/// system temp dir), or `None` after saying why the comparison is skipped.
/// Under `EIDETIC_REQUIRE_ENGINE=1` skipping fails instead.
fn test_engine() -> Option<PathBuf> {
    let required = std::env::var("EIDETIC_REQUIRE_ENGINE").is_ok_and(|v| v == "1");
    let skip = |why: &str| {
        assert!(!required, "EIDETIC_REQUIRE_ENGINE=1, but {why}");
        eprintln!("skipping: {why}");
        None
    };
    let Some(dir) = std::env::var_os("EIDETIC_TEST_ENGINE_DIR").map(PathBuf::from) else {
        return skip(
            "set EIDETIC_TEST_ENGINE_DIR to an installed <EIDETIC_CACHE_DIR>/engine to compare \
             the ffmpeg and HyperFrames engines",
        );
    };
    assert!(
        dir.file_name().is_some_and(|n| n == "engine"),
        "EIDETIC_TEST_ENGINE_DIR must be a <EIDETIC_CACHE_DIR>/engine dir: {}",
        dir.display()
    );
    if eidetic_ingest::video::ffmpeg().is_none() {
        return skip("ffmpeg not installed");
    }
    if let Err(e) = eidetic_render::engine::check_toolchain() {
        return skip(&e.to_string());
    }
    Some(dir)
}

/// An MCP server rendering with the engine in `engine_dir`.
fn engine_mcp(home: &Path, engine_dir: &Path) -> Mcp {
    let cache = engine_dir.parent().expect("an engine dir has a parent");
    Mcp::start_env(home, &[], &[("EIDETIC_CACHE_DIR", cache)])
}

const RGB_RED: [u8; 3] = [255, 0, 0];
const RGB_LIME: [u8; 3] = [0, 255, 0];
const RGB_BLUE: [u8; 3] = [0, 0, 255];
const RGB_WHITE: [u8; 3] = [255, 255, 255];

/// Four 4 s solid-colour 320x180@30 H.264 clips in `dir`: red, lime, blue,
/// white.
fn solid_clips(dir: &Path) -> Vec<PathBuf> {
    ["ff0000", "00ff00", "0000ff", "ffffff"]
        .iter()
        .map(|hex| {
            let path = dir.join(format!("{hex}.mp4"));
            ffmpeg(&[
                "-f",
                "lavfi",
                "-i",
                &format!("color=c=0x{hex}:s=320x180:r=30:d=4"),
                "-pix_fmt",
                "yuv420p",
                path.to_str().unwrap(),
            ]);
            path
        })
        .collect()
}

fn clip_slot(source: &Path, duration: f64, transition_in: Value) -> SlotSpec {
    SlotSpec {
        source: source.to_path_buf(),
        kind: "video",
        start: 0.0,
        duration,
        transition_in,
    }
}

/// Render `project` through `mcp` with `engine` and move the result to
/// `dir/<name>.mp4`.
fn render_aside(mcp: &mut Mcp, project: &Path, engine: &str, preview: bool, name: &str) -> PathBuf {
    let out = mcp
        .call(
            "render",
            json!({"project": project.to_str().unwrap(), "engine": engine, "preview": preview}),
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    let rendered = PathBuf::from(out["output"].as_str().unwrap());
    let aside = rendered.with_file_name(format!("{name}.mp4"));
    std::fs::rename(&rendered, &aside).unwrap();
    aside
}

/// RGB of the 2x2 block at (`x`, `y`) of frame `n` of `video`.
fn pixel_at_frame(video: &Path, n: u32, x: u32, y: u32) -> [u8; 3] {
    let ffmpeg = eidetic_ingest::video::ffmpeg().unwrap();
    let out = Command::new(ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(video)
        .args([
            "-vf",
            &format!("select=eq(n\\,{n}),crop=2:2:{x}:{y},format=rgb24"),
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-",
        ])
        .output()
        .unwrap();
    assert!(out.stdout.len() >= 3, "no frame {n} in {}", video.display());
    [out.stdout[0], out.stdout[1], out.stdout[2]]
}

fn near(a: [u8; 3], b: [u8; 3], tolerance: u8) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= tolerance)
}

/// Where blackdetect finds black runs of 1 frame or more start, in seconds.
fn black_starts(video: &Path) -> Vec<f64> {
    let out = Command::new(eidetic_ingest::video::ffmpeg().unwrap())
        .args(["-v", "info", "-i"])
        .arg(video)
        .args([
            "-vf",
            "blackdetect=d=0.03:pix_th=0.02",
            "-an",
            "-f",
            "null",
            "-",
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stderr)
        .split("black_start:")
        .skip(1)
        .map(|s| s.split_whitespace().next().unwrap().parse().unwrap())
        .collect()
}

/// One field (`nb_read_frames`, `color_range`, `sample_rate`, …) of each
/// stream of `video` that `streams` selects (`v:0`, `a`), one line each,
/// by ffprobe.
fn stream_field(video: &Path, streams: &str, field: &str) -> String {
    let out = Command::new(eidetic_ingest::video::ffprobe().unwrap())
        .args(["-v", "error", "-count_frames", "-select_streams", streams])
        .args([
            "-show_entries",
            &format!("stream={field}"),
            "-of",
            "csv=p=0",
        ])
        .arg(video)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn frames(video: &Path) -> i64 {
    stream_field(video, "v:0", "nb_read_frames")
        .parse()
        .unwrap()
}

/// The MD5 of a file's decoded audio.
fn audio_md5(video: &Path) -> String {
    let out = Command::new(eidetic_ingest::video::ffmpeg().unwrap())
        .args(["-v", "error", "-i"])
        .arg(video)
        .args(["-map", "0:a", "-f", "md5", "-"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The same project of four solid-colour clips (cut, a 0.5 s crossfade,
/// cut, music under it) rendered by both engines, full size and preview,
/// cuts and blends in the same frames, black only in the tail fade, the
/// same length, tag and audio, the music normalised to -14 LUFS.
#[test]
fn both_engines_cut_the_same_reel_at_full_and_preview_size() {
    let Some(engine_dir) = test_engine() else {
        return;
    };
    let home = scratch();
    let dir = home.path();
    let clips = solid_clips(dir);
    let track = loud_track(dir);
    let project = write_project(
        dir,
        (320, 180),
        "pad",
        &[
            clip_slot(&clips[0], 1.0, json!("cut")),
            clip_slot(&clips[1], 1.5, json!("cut")),
            clip_slot(&clips[2], 1.0, json!({"crossfade": {"secs": 0.5}})),
            clip_slot(&clips[3], 1.5, json!("cut")),
        ],
    );
    let mut v = saved(&project);
    v["audio"] = json!(track);
    v["audio_start"] = json!(0.0);
    std::fs::write(&project, serde_json::to_vec(&v).unwrap()).unwrap();
    let tag = format!("eidetic-project:{}", v["id"].as_str().unwrap());

    let mut mcp = engine_mcp(dir, &engine_dir);
    for (preview, (w, h)) in [(false, (320, 180)), (true, (160, 90))] {
        let size = if preview { "preview" } else { "full" };
        let outputs: Vec<(&str, PathBuf)> = ["ffmpeg", "hyperframes"]
            .into_iter()
            .map(|e| {
                (
                    e,
                    render_aside(&mut mcp, &project, e, preview, &format!("{e}-{size}")),
                )
            })
            .collect();
        let (cx, cy) = ((w / 2) & !1, (h / 2) & !1);
        for (engine, out) in &outputs {
            let what = format!("{engine} {size}");
            assert_eq!(size_of(out), (w as i64, h as i64), "{what}");
            assert_eq!(video_format(out), "High,yuv420p", "{what}");
            let range = stream_field(out, "v:0", "color_range");
            if *engine == "hyperframes" {
                assert_eq!(range, "tv", "{what}");
            } else {
                assert_ne!(range, "pc", "{what}");
            }
            assert_eq!(comment_tag(out), tag, "{what}");
            // The cuts at 1.0 s and 3.5 s, a frame either side.
            for (n, want) in [
                (29, RGB_RED),
                (31, RGB_LIME),
                (104, RGB_BLUE),
                (106, RGB_WHITE),
            ] {
                let got = pixel_at_frame(out, n, cx, cy);
                assert!(
                    near(got, want, 12),
                    "{what}: frame {n} is {got:?}, want {want:?}"
                );
            }
            // Mid crossfade (2.5–3.0 s): lime and blue, nearly half each.
            let [r, g, b] = pixel_at_frame(out, 82, cx, cy);
            assert!(
                r < 40 && (80..175).contains(&g) && (80..175).contains(&b),
                "{what}: frame 82 is {:?}, not a blend",
                [r, g, b]
            );
            let blacks = black_starts(out);
            assert!(
                blacks.iter().all(|&s| s >= 4.5 - 1.0 / 30.0),
                "{what}: black outside the tail fade at {blacks:?}"
            );
            let n = frames(out);
            assert!((149..=151).contains(&n), "{what}: {n} frames");
            // The loud master is normalised whichever engine drew the video.
            let (i, tp, _) = loudness(out);
            assert!((-15.0..=-13.0).contains(&i), "{what}: {i} LUFS");
            assert!(tp <= -1.0, "{what}: true peak {tp} dBTP");
        }
        let (f, hf) = (&outputs[0].1, &outputs[1].1);
        assert!(
            (frames(f) - frames(hf)).abs() <= 1,
            "{size}: {} vs {} frames",
            frames(f),
            frames(hf)
        );
        assert_eq!(audio_md5(f), audio_md5(hf), "{size}: the music differs");
    }
}

/// GLSL smoothstep, as vf_xfade.c has it.
fn smoothstep(e0: f64, e1: f64, x: f64) -> f64 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// xfade `fadeblack` from solid `a` to solid `b` at progress `p` (1 → 0
/// across the joint), in RGB: weights `wa`/`wb`, and the rest of the
/// mix is luma 0, which lies 16/219 of the RGB range below black.
fn fadeblack(a: [u8; 3], b: [u8; 3], p: f64) -> [u8; 3] {
    let wa = smoothstep(0.8, 1.0, p) * p;
    let wb = (1.0 - smoothstep(0.2, 1.0, p)) * (1.0 - p);
    let lift = 255.0 * 16.0 / 219.0 * (1.0 - wa - wb);
    let mix = |i: usize| {
        (wa * f64::from(a[i]) + wb * f64::from(b[i]) - lift)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    [mix(0), mix(1), mix(2)]
}

/// Dip to black, slide and whip a quarter, half and three quarters of the
/// way in: ffmpeg's xfade against the formulas the effects engine's
/// composition reproduces, and, with an engine to test (see
/// [`test_engine`]), the effects engine against both.
#[test]
fn dips_and_slides_match_ffmpegs_xfade() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let engine_dir = test_engine();
    let home = scratch();
    let dir = home.path();
    let clips = solid_clips(dir);
    // Joints at 1 s (dip, 24 frames), 2 s (slide, 12) and 3 s (whip, 12),
    // no music: the effects engine's output is remuxed only for its tag.
    let project = write_project(
        dir,
        (320, 180),
        "pad",
        &[
            clip_slot(&clips[0], 1.0, json!("cut")),
            clip_slot(&clips[1], 1.0, json!({"dip_to_black": {"secs": 0.8}})),
            clip_slot(&clips[2], 1.0, json!({"slide": {"secs": 0.4}})),
            clip_slot(&clips[3], 1.0, json!({"whip": {"secs": 0.4}})),
        ],
    );
    let tag = format!(
        "eidetic-project:{}",
        saved(&project)["id"].as_str().unwrap()
    );
    let mut mcp = match &engine_dir {
        Some(engine_dir) => engine_mcp(dir, engine_dir),
        None => Mcp::start(dir),
    };
    let mut outputs = vec![render_aside(&mut mcp, &project, "ffmpeg", false, "ffmpeg")];
    if engine_dir.is_some() {
        outputs.push(render_aside(
            &mut mcp,
            &project,
            "hyperframes",
            false,
            "hyperframes",
        ));
    }
    for out in &outputs {
        assert_eq!(comment_tag(out), tag, "{}", out.display());
        assert_eq!(video_format(out), "High,yuv420p", "{}", out.display());
    }
    let (w, cy) = (320u32, 90u32);
    let pixels = |n: u32, x: u32| -> Vec<[u8; 3]> {
        outputs
            .iter()
            .map(|o| pixel_at_frame(o, n, x, cy))
            .collect()
    };

    // The dip (red → lime from frame 30, 24 frames), at the centre.
    for k in [6u32, 12, 18] {
        let n = 30 + k;
        let want = fadeblack(RGB_RED, RGB_LIME, 1.0 - f64::from(k) / 24.0);
        let got = pixels(n, 160);
        eprintln!("dip frame {n}: want {want:?}, got {got:?} (ffmpeg, hyperframes)");
        for px in &got {
            assert!(near(*px, want, 8), "dip frame {n}: {got:?}, want {want:?}");
        }
    }

    // Slide (lime → blue) and whip (blue → white): the incoming shot covers
    // x >= z (slide) or x < W - z (whip), z = floor(P * W).
    for (at, outgoing, incoming, whip) in [
        (60, RGB_LIME, RGB_BLUE, false),
        (90, RGB_BLUE, RGB_WHITE, true),
    ] {
        for k in [3u32, 6, 9] {
            let n = at + k;
            let z = (f64::from(12 - k) / 12.0 * f64::from(w)).floor() as u32;
            let edge = if whip { w - z } else { z };
            for x in [w / 4, 3 * w / 4, edge.saturating_sub(8), edge + 8] {
                if x.abs_diff(edge) < 8 || x > w - 2 {
                    continue;
                }
                let want = if (x >= edge) != whip {
                    incoming
                } else {
                    outgoing
                };
                let got = pixels(n, x);
                let what = format!("{} frame {n} x={x}", if whip { "whip" } else { "slide" });
                for px in &got {
                    assert!(near(*px, want, 12), "{what}: {got:?}, want {want:?}");
                }
            }
        }
    }
}

/// Frame `n` of `video` as rgb24 rows.
fn frame_rgb(video: &Path, n: u32) -> Vec<u8> {
    let out = Command::new(eidetic_ingest::video::ffmpeg().unwrap())
        .args(["-v", "error", "-i"])
        .arg(video)
        .args([
            "-vf",
            &format!("select=eq(n\\,{n}),format=rgb24"),
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-",
        ])
        .output()
        .unwrap();
    assert!(
        !out.stdout.is_empty(),
        "no frame {n} in {}",
        video.display()
    );
    out.stdout
}

/// Every decoded frame's MD5, as ffmpeg's framemd5 muxer lists them.
fn framemd5(video: &Path) -> String {
    let out = Command::new(eidetic_ingest::video::ffmpeg().unwrap())
        .args(["-v", "error", "-i"])
        .arg(video)
        .args(["-map", "0:v", "-f", "framemd5", "-"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A title over slots 2-3 of four 1 s grey clips, at full size and as a
/// preview: its bright pixels appear only inside the range (frames 15 and
/// 105 are plain grey, frame 60 is not) and only inside the safe zone, even
/// for a title and a subtitle of wide capitals, and two renders give the
/// same frames.
#[test]
fn a_title_draws_only_inside_its_range_and_safe_zone_identically_twice() {
    let Some(engine_dir) = test_engine() else {
        return;
    };
    let home = scratch();
    let dir = home.path();
    let grey = dir.join("grey.mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=0x303030:s=1080x1920:r=30:d=2",
        "-pix_fmt",
        "yuv420p",
        grey.to_str().unwrap(),
    ]);
    let slots: Vec<SlotSpec> = (0..4)
        .map(|_| clip_slot(&grey, 1.0, json!("cut")))
        .collect();
    let project = write_project(dir, (1080, 1920), "pad", &slots);
    let mut v = saved(&project);
    v["version"] = json!(3);
    v["effects"] = json!([{"effect": "title", "version": 1, "first": 2, "last": 3,
                           "params": {"text": "Kashmir in winter", "subtitle": "2026"}}]);
    std::fs::write(&project, serde_json::to_vec_pretty(&v).unwrap()).unwrap();

    let mut mcp = engine_mcp(dir, &engine_dir);
    // auto picks the effects engine for a project with effects.
    let out = mcp
        .call("render", json!({"project": project.to_str().unwrap()}))
        .unwrap();
    assert_eq!(out["engine"], "auto");
    assert_eq!(out["rendered_with"], "hyperframes");
    let first = PathBuf::from(out["output"].as_str().unwrap()).with_file_name("first.mp4");
    std::fs::rename(dir.join("reel.mp4"), &first).unwrap();
    let again = render_aside(&mut mcp, &project, "hyperframes", false, "again");
    assert_eq!(framemd5(&first), framemd5(&again), "two renders differ");
    let preview = render_aside(&mut mcp, &project, "hyperframes", true, "preview");
    // Wide capitals run wider than the per-character width the first size
    // assumes, so only the measured shrink keeps them in the safe zone; the
    // subtitle's one long word needs a shrink of its own.
    v["effects"][0]["params"] = json!({"text": "WMWMWMWMWMWM",
                                       "subtitle": "WMWMWMWMWMWMWMWMWMWMWMWMWMWMWMWMWMWMWMWM"});
    std::fs::write(&project, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    let wide = render_aside(&mut mcp, &project, "hyperframes", false, "wide");

    for (video, (w, h)) in [
        (&first, (1080usize, 1920usize)),
        (&preview, (540, 960)),
        (&wide, (1080, 1920)),
    ] {
        let what = video.file_name().unwrap().to_string_lossy().into_owned();
        // The safe zone scaled to this frame, with a pixel of slack for
        // antialiased edges.
        let (sx, sy) = (w as f64 / 1080.0, h as f64 / 1920.0);
        let (x0, y0, x1, y1) = (
            120.0 * sx - 1.0,
            288.0 * sy - 1.0,
            888.0 * sx + 1.0,
            1248.0 * sy + 1.0,
        );
        let bright = |frame: &[u8]| -> Vec<(usize, usize)> {
            assert_eq!(frame.len(), w * h * 3, "{what}");
            frame
                .chunks(3)
                .enumerate()
                .filter(|(_, px)| px.iter().any(|&c| c >= 160))
                .map(|(i, _)| (i % w, i / w))
                .collect()
        };
        for n in [15, 105] {
            let frame = frame_rgb(video, n);
            assert!(
                bright(&frame).is_empty(),
                "{what}: title pixels in frame {n}"
            );
            let off = frame.iter().filter(|&&c| c.abs_diff(0x30) > 12).count();
            assert_eq!(off, 0, "{what}: frame {n} is not the plain grey clip");
        }
        let lit = bright(&frame_rgb(video, 60));
        assert!(
            lit.len() > 500,
            "{what}: frame 60 shows no title ({} px)",
            lit.len()
        );
        let outside: Vec<_> = lit
            .iter()
            .filter(|&&(x, y)| {
                let (x, y) = (x as f64, y as f64);
                x < x0 || x > x1 || y < y0 || y > y1
            })
            .take(5)
            .collect();
        assert!(
            outside.is_empty(),
            "{what}: title pixels outside the safe zone at {outside:?}"
        );
    }

    // The ffmpeg engine cannot draw it.
    let err = mcp
        .call(
            "render",
            json!({"project": project.to_str().unwrap(), "engine": "ffmpeg"}),
        )
        .unwrap_err();
    assert!(
        err.contains("eidetic engine install") && err.contains("title"),
        "{err}"
    );
}

/// A shape-split over slots 2-6 of six 1 s slots, each a solid colour from
/// a 2 s clip (so the slots held longest run out of footage and hold their
/// last frame): each slot shows only from its own reel start,
/// fills its final shape once opened, and grows from where its shape
/// starts; two renders give the same frames; nothing in the range is black;
/// with music only the composition's tail fade is.
#[test]
fn a_shape_split_opens_each_slot_on_its_beat_identically_twice() {
    let Some(engine_dir) = test_engine() else {
        return;
    };
    let home = scratch();
    let dir = home.path();
    let colours: [[u8; 3]; 6] = [
        [255, 0, 0],
        [0, 255, 0],
        [0, 0, 255],
        [255, 255, 0],
        [0, 255, 255],
        [255, 0, 255],
    ];
    let slots: Vec<SlotSpec> = colours
        .iter()
        .map(|c| {
            let hex = format!("{:02x}{:02x}{:02x}", c[0], c[1], c[2]);
            let path = dir.join(format!("{hex}.mp4"));
            ffmpeg(&[
                "-f",
                "lavfi",
                "-i",
                &format!("color=c=0x{hex}:s=360x640:r=30:d=2"),
                "-pix_fmt",
                "yuv420p",
                path.to_str().unwrap(),
            ]);
            clip_slot(&path, 1.0, json!("cut"))
        })
        .collect();
    let project = write_project(dir, (360, 640), "pad", &slots);
    let mut v = saved(&project);
    v["version"] = json!(4);
    v["effects"] = json!([{"effect": "shape-split", "version": 1, "first": 2, "last": 6,
                           "params": {"shapes": ["wedge", "slice", "slice", "iris"]}}]);
    std::fs::write(&project, serde_json::to_vec_pretty(&v).unwrap()).unwrap();

    let mut mcp = engine_mcp(dir, &engine_dir);
    let first = render_aside(&mut mcp, &project, "hyperframes", false, "first");
    let again = render_aside(&mut mcp, &project, "hyperframes", false, "again");
    assert_eq!(framemd5(&first), framemd5(&again), "two renders differ");

    // Per slot of the range: its index, reel start, opening seconds, a
    // point well inside its final shape and off every stroke, and one near
    // where it grows from (None for the base, which cuts in whole, and for
    // the iris, whose expo-in-out start is too slow to show in a frame or
    // two).
    type Opening = (usize, f64, f64, (u32, u32), Option<(u32, u32)>);
    let openings: [Opening; 5] = [
        (1, 1.0, 0.0, (180, 320), None),
        // The wedge fans out from the anti-diagonal.
        (2, 2.0, 0.32, (300, 560), Some((200, 300))),
        // Two slices: the left one opens down from the top, the right one
        // up from the bottom.
        (3, 3.0, 0.32, (72, 320), Some((72, 40))),
        (4, 4.0, 0.32, (288, 320), Some((288, 600))),
        // The iris opens from the centre.
        (5, 5.0, 0.55, (180, 320), None),
    ];
    for (slot, at, secs, (x, y), early) in openings {
        let colour = colours[slot];
        let start = (at * 30.0).round() as u32;
        let before = pixel_at_frame(&first, start - 1, x, y);
        assert!(
            !near(before, colour, 12),
            "slot {} shows at frame {} before its start: {before:?}",
            slot + 1,
            start - 1
        );
        let open = ((at + secs) * 30.0).ceil() as u32 + 1;
        let after = pixel_at_frame(&first, open, x, y);
        assert!(
            near(after, colour, 12),
            "slot {}: frame {open} at ({x}, {y}) is {after:?}, want {colour:?}",
            slot + 1
        );
        if let Some((ex, ey)) = early {
            let shown = (start + 1..=start + 2)
                .any(|n| near(pixel_at_frame(&first, n, ex, ey), colour, 12));
            assert!(
                shown,
                "slot {} has not appeared at ({ex}, {ey}) by frame {}",
                slot + 1,
                start + 2
            );
        }
    }
    let blacks = black_starts(&first);
    assert!(blacks.is_empty(), "black at {blacks:?}");

    // With music the picture fades in the composition over the last 0.5 s,
    // the range ending the reel.
    let track = dir.join("track.wav");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=44100:duration=7",
        track.to_str().unwrap(),
    ]);
    v["audio"] = json!(track);
    std::fs::write(&project, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    let music = render_aside(&mut mcp, &project, "hyperframes", false, "music");
    let blacks = black_starts(&music);
    assert!(
        blacks.iter().all(|&s| s >= 5.5 - 1.0 / 30.0),
        "black outside the tail fade at {blacks:?}"
    );
    let end = pixel_at_frame(&music, 179, 180, 320);
    assert!(end.iter().all(|&c| c < 64), "the last frame is {end:?}");
}

// -- text-behind-subject (needs the engine, the person-matte model and the
// matte fixtures) ------------------------------------------------------------

/// The models cache holding the person-matte model and the
/// `EIDETIC_MATTE_FIXTURES` dir, or `None` after saying why. Under
/// `EIDETIC_REQUIRE_MATTE=1` skipping fails instead.
fn matte_setup() -> Option<(PathBuf, PathBuf)> {
    let required = std::env::var("EIDETIC_REQUIRE_MATTE").is_ok_and(|v| v == "1");
    let skip = |why: String| {
        assert!(!required, "EIDETIC_REQUIRE_MATTE=1, but {why}");
        eprintln!("skipping: {why}");
        None
    };
    let models = match eidetic_core::Config::from_env() {
        Ok(c) => c.paths.models_cache,
        Err(e) => return skip(format!("no models cache: {e}")),
    };
    let model = eidetic_ml::matte::model_path(&models);
    if !model.is_file() {
        return skip(format!(
            "no person-matte model at {} (adding a text-behind-subject or subject-pop fetches \
             it)",
            model.display()
        ));
    }
    let Some(fixtures) = std::env::var_os("EIDETIC_MATTE_FIXTURES").map(PathBuf::from) else {
        return skip("set EIDETIC_MATTE_FIXTURES to the dir holding selfie-sky.mp4".into());
    };
    if !fixtures.join("selfie-sky.mp4").is_file() {
        return skip(format!("no selfie-sky.mp4 in {}", fixtures.display()));
    }
    Some((models, fixtures))
}

/// Whether `px` reads as the text's colour, lime, through H.264.
fn is_lime(px: &[u8]) -> bool {
    px[0] < 90 && px[1] > 200 && px[2] < 90
}

/// Three slots of selfie-sky.mp4 (a 2 s clip), the middle one (0.5-2.1 s
/// of the reel, from 0.4 s into the clip, once the tree in its first frames
/// has left the band) under a lime
/// text-behind-subject: once the letters have landed, the text's upper
/// part shows lime above the head, and where the matte covers the head the
/// person shows through (as in the same reel without the effect); outside
/// the slot no text pixel appears; two renders give the same frames.
#[test]
fn text_behind_subject_puts_the_person_over_the_text_identically_twice() {
    let Some(engine_dir) = test_engine() else {
        return;
    };
    let Some((models, fixtures)) = matte_setup() else {
        return;
    };
    let home = scratch();
    let dir = home.path();
    let selfie = fixtures.join("selfie-sky.mp4");
    let length = eidetic_ingest::video::probe(&selfie)
        .unwrap()
        .and_then(|p| p.duration_secs)
        .unwrap_or(0.0);
    assert!(
        length >= 2.0,
        "selfie-sky.mp4 runs {length:.2} s; it needs 2"
    );
    let project = write_project(
        dir,
        (1080, 1920),
        "cover",
        &[
            clip_slot(&selfie, 0.5, json!("cut")),
            SlotSpec {
                start: 0.4,
                ..clip_slot(&selfie, 1.6, json!("cut"))
            },
            clip_slot(&selfie, 0.5, json!("cut")),
        ],
    );
    let mut v = saved(&project);
    v["version"] = json!(5);
    v["effects"] = json!([{"effect": "text-behind-subject", "version": 1, "first": 2,
                           "last": 2, "params": {"text": "SKY", "colour": "#00ff00"}}]);
    std::fs::write(&project, serde_json::to_vec_pretty(&v).unwrap()).unwrap();

    let cache = engine_dir.parent().expect("an engine dir has a parent");
    let mut mcp = Mcp::start_env(
        dir,
        &[],
        &[
            ("EIDETIC_CACHE_DIR", cache),
            ("EIDETIC_MODELS_CACHE", &models),
        ],
    );
    let first = render_aside(&mut mcp, &project, "hyperframes", false, "first");
    let again = render_aside(&mut mcp, &project, "hyperframes", false, "again");
    assert_eq!(framemd5(&first), framemd5(&again), "two renders differ");
    v["effects"] = json!([]);
    std::fs::write(&project, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    let plain = render_aside(&mut mcp, &project, "hyperframes", false, "plain");

    let (w, h) = (1080usize, 1920usize);
    let mut matte =
        eidetic_ml::matte::PersonMatte::load(&models, eidetic_ml::Fetch::CachedOnly).unwrap();
    // 1.25 s into the slot: every letter has landed (0.3 + 2 x 0.06 +
    // 0.75 s) and the exit (its last 0.25 s) has not begun.
    let n = 52;
    let a = frame_rgb(&first, n);
    let b = frame_rgb(&plain, n);
    let shot = image::RgbImage::from_raw(w as u32, h as u32, b.clone()).unwrap();
    let mask = matte.matte(&shot).unwrap();
    let person = |x: usize, y: usize| mask.get_pixel(x as u32, y as u32)[0];
    let text: Vec<(usize, usize)> = (0..w * h)
        .filter(|&i| is_lime(&a[3 * i..3 * i + 3]) && !is_lime(&b[3 * i..3 * i + 3]))
        .map(|i| (i % w, i / w))
        .collect();
    assert!(text.len() > 2000, "{} text pixels at frame {n}", text.len());
    let (x0, x1) = (
        text.iter().map(|p| p.0).min().unwrap(),
        text.iter().map(|p| p.0).max().unwrap(),
    );
    let (y0, y1) = (
        text.iter().map(|p| p.1).min().unwrap(),
        text.iter().map(|p| p.1).max().unwrap(),
    );
    eprintln!("text box x {x0}-{x1}, y {y0}-{y1}, {} px", text.len());
    assert!(
        x0 >= 118 && x1 <= 890,
        "text x {x0}-{x1} leaves the safe zone"
    );
    // The head top: the first row of the box with the person across it.
    let head_top = (y0..=y1)
        .find(|&y| (x0..=x1).filter(|&x| person(x, y) >= 128).count() >= 8)
        .unwrap_or_else(|| panic!("the person does not reach the text box y {y0}-{y1}"));
    let above = text.iter().filter(|&&(_, y)| y < head_top).count();
    assert!(
        above > 1000,
        "{above} text pixels above the head top y {head_top}"
    );
    // Where the matte is surely the person inside the box, the person shows.
    let (mut covered, mut lime, mut diff) = (0usize, 0usize, 0u64);
    for y in head_top..=y1 {
        for x in x0..=x1 {
            if person(x, y) < 230 {
                continue;
            }
            let i = 3 * (y * w + x);
            covered += 1;
            lime += usize::from(is_lime(&a[i..i + 3]));
            diff += (0..3)
                .map(|c| u64::from(a[i + c].abs_diff(b[i + c])))
                .sum::<u64>();
        }
    }
    eprintln!(
        "head top y {head_top}: {covered} person px in the box, {lime} lime, mean diff {:.1}",
        diff as f64 / (3 * covered.max(1)) as f64
    );
    assert!(
        covered > 500,
        "the head covers only {covered} px of the text box"
    );
    assert!(
        lime * 100 <= covered,
        "{lime} of {covered} person px are the text colour"
    );
    assert!(
        diff as f64 / ((3 * covered) as f64) < 12.0,
        "the person over the text differs from the shot"
    );

    // Outside the slot (0.25 s and 2.35 s) no text pixel appears.
    for n in [7, 70] {
        let (a, b) = (frame_rgb(&first, n), frame_rgb(&plain, n));
        let extra = (0..w * h)
            .filter(|&i| is_lime(&a[3 * i..3 * i + 3]) && !is_lime(&b[3 * i..3 * i + 3]))
            .count();
        assert_eq!(
            extra, 0,
            "frame {n} has {extra} text pixels outside the slot"
        );
    }
}

/// Per pixel of a `w`x`h` mask, how many of `on`'s pixels lie in the
/// square of side `2 r + 1` around it (clipped at the frame's edges).
fn box_counts(on: &[bool], w: usize, h: usize, r: usize) -> Vec<usize> {
    // A summed-area table, one row and column of zeros in front.
    let mut sat = vec![0usize; (w + 1) * (h + 1)];
    for y in 0..h {
        for x in 0..w {
            sat[(y + 1) * (w + 1) + x + 1] =
                usize::from(on[y * w + x]) + sat[y * (w + 1) + x + 1] + sat[(y + 1) * (w + 1) + x]
                    - sat[y * (w + 1) + x];
        }
    }
    (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            let (x0, y0) = (x.saturating_sub(r), y.saturating_sub(r));
            let (x1, y1) = ((x + r + 1).min(w), (y + r + 1).min(h));
            sat[y1 * (w + 1) + x1] + sat[y0 * (w + 1) + x0]
                - sat[y0 * (w + 1) + x1]
                - sat[y1 * (w + 1) + x0]
        })
        .collect()
}

/// Three slots of selfie-sky.mp4, the middle one (0.5-2.1 s of the reel,
/// from 0.4 s into the clip) under a subject-pop: two renders give the same
/// frames; once the treated copy has faded in, the background well away
/// from the person changes the way each mode says (dim darker, mono
/// greyer, blur smoother) while the person's core stays as filmed; outside
/// the slot the frame is the shot's.
#[test]
fn subject_pop_treats_the_background_and_keeps_the_person_identically_twice() {
    let Some(engine_dir) = test_engine() else {
        return;
    };
    let Some((models, fixtures)) = matte_setup() else {
        return;
    };
    let home = scratch();
    let dir = home.path();
    let selfie = fixtures.join("selfie-sky.mp4");
    let project = write_project(
        dir,
        (1080, 1920),
        "cover",
        &[
            clip_slot(&selfie, 0.5, json!("cut")),
            SlotSpec {
                start: 0.4,
                ..clip_slot(&selfie, 1.6, json!("cut"))
            },
            clip_slot(&selfie, 0.5, json!("cut")),
        ],
    );
    let mut v = saved(&project);
    v["version"] = json!(6);
    let with = |v: &mut Value, effects: Value| {
        v["effects"] = effects;
        std::fs::write(&project, serde_json::to_vec_pretty(v).unwrap()).unwrap();
    };
    let pop = |background: &str| {
        json!([{"effect": "subject-pop", "version": 1, "first": 2, "last": 2,
                "params": {"background": background}}])
    };
    let cache = engine_dir.parent().expect("an engine dir has a parent");
    let mut mcp = Mcp::start_env(
        dir,
        &[],
        &[
            ("EIDETIC_CACHE_DIR", cache),
            ("EIDETIC_MODELS_CACHE", &models),
        ],
    );
    with(&mut v, pop("dim"));
    let dim = render_aside(&mut mcp, &project, "hyperframes", false, "dim");
    let again = render_aside(&mut mcp, &project, "hyperframes", false, "again");
    assert_eq!(framemd5(&dim), framemd5(&again), "two renders differ");
    with(&mut v, pop("mono"));
    let mono = render_aside(&mut mcp, &project, "hyperframes", false, "mono");
    with(&mut v, pop("blur"));
    let blur = render_aside(&mut mcp, &project, "hyperframes", false, "blur");
    with(&mut v, json!([]));
    let plain = render_aside(&mut mcp, &project, "hyperframes", false, "plain");

    let (w, h) = (1080usize, 1920usize);
    // 1.0 s into the slot: the fade (0.2-0.6 s in) is over.
    let n = 45;
    let b = frame_rgb(&plain, n);
    let shot = image::RgbImage::from_raw(w as u32, h as u32, b.clone()).unwrap();
    let mask = eidetic_ml::matte::PersonMatte::load(&models, eidetic_ml::Fetch::CachedOnly)
        .unwrap()
        .matte(&shot)
        .unwrap();
    let m = mask.as_raw();
    // The background: no person within 24 px. The core: the person
    // everywhere within 8 px.
    let near = box_counts(&m.iter().map(|&a| a >= 10).collect::<Vec<_>>(), w, h, 24);
    let background: Vec<usize> = (0..w * h).filter(|&i| near[i] == 0).collect();
    let solid = box_counts(&m.iter().map(|&a| a >= 240).collect::<Vec<_>>(), w, h, 8);
    let core: Vec<usize> = (0..w * h).filter(|&i| solid[i] == 17 * 17).collect();
    eprintln!(
        "frame {n}: {} background px, {} core px",
        background.len(),
        core.len()
    );
    assert!(
        background.len() > 50_000,
        "{} background px",
        background.len()
    );
    assert!(core.len() > 20_000, "{} core px", core.len());

    let luma = |f: &[u8], i: usize| {
        0.2126 * f64::from(f[3 * i])
            + 0.7152 * f64::from(f[3 * i + 1])
            + 0.0722 * f64::from(f[3 * i + 2])
    };
    let mean = |px: &[usize], g: &dyn Fn(usize) -> f64| {
        px.iter().map(|&i| g(i)).sum::<f64>() / px.len() as f64
    };
    let chroma = |f: &[u8], i: usize| {
        let [r, g, bl] = [f[3 * i], f[3 * i + 1], f[3 * i + 2]].map(f64::from);
        (r - g).abs() + (g - bl).abs()
    };
    // The luma step to the right and below, where both neighbours are in
    // the frame.
    let gradient = |f: &[u8], i: usize| {
        let (x, y) = (i % w, i / w);
        if x + 1 >= w || y + 1 >= h {
            return 0.0;
        }
        (luma(f, i + 1) - luma(f, i)).abs() + (luma(f, i + w) - luma(f, i)).abs()
    };
    let diff = |a: &[u8], px: &[usize]| {
        mean(px, &|i| {
            (0..3)
                .map(|c| f64::from(a[3 * i + c].abs_diff(b[3 * i + c])))
                .sum::<f64>()
                / 3.0
        })
    };
    for (name, video) in [("dim", &dim), ("mono", &mono), ("blur", &blur)] {
        let a = frame_rgb(video, n);
        let core_diff = diff(&a, &core);
        let changed = diff(&a, &background);
        eprintln!("{name}: background differs by {changed:.1}, the core by {core_diff:.1}");
        assert!(
            changed > 2.0,
            "{name}: the background is unchanged ({changed:.1})"
        );
        assert!(
            core_diff < 12.0,
            "{name}: the person differs by {core_diff:.1}"
        );
        match name {
            "dim" => {
                let (was, now) = (
                    mean(&background, &|i| luma(&b, i)),
                    mean(&background, &|i| luma(&a, i)),
                );
                eprintln!("dim: background luma {was:.1} -> {now:.1}");
                assert!(now < 0.85 * was, "dim: luma {was:.1} -> {now:.1}");
            }
            "mono" => {
                let (was, now) = (
                    mean(&background, &|i| chroma(&b, i)),
                    mean(&background, &|i| chroma(&a, i)),
                );
                eprintln!("mono: background chroma {was:.1} -> {now:.1}");
                assert!(now < 0.5 * was, "mono: chroma {was:.1} -> {now:.1}");
            }
            _ => {
                // How much smoother depends on the sky's texture; the
                // synthetic edge test measures the blur's strength.
                let (was, now) = (
                    mean(&background, &|i| gradient(&b, i)),
                    mean(&background, &|i| gradient(&a, i)),
                );
                eprintln!("blur: background gradient {was:.2} -> {now:.2}");
                assert!(now < was, "blur: gradient {was:.2} -> {now:.2}");
            }
        }
    }
    // In slot 1, before the treated copy fades in, and in slot 3, after it
    // has, the frame is the shot's.
    for n in [7, 70] {
        let (a, b) = (frame_rgb(&dim, n), frame_rgb(&plain, n));
        let off = a
            .iter()
            .zip(&b)
            .map(|(x, y)| f64::from(x.abs_diff(*y)))
            .sum::<f64>()
            / a.len() as f64;
        assert!(off < 3.0, "frame {n} differs from the shot by {off:.2}");
    }
}

/// club-busy.mp4 holds almost no person, so the render refuses a
/// subject-pop over it with the frame's time and writes no reel. The
/// project is written directly, so no edit's sampled check stands in front
/// of the render's.
#[test]
fn a_subject_pop_over_no_person_is_refused_by_the_render() {
    let Some(engine_dir) = test_engine() else {
        return;
    };
    let Some((models, fixtures)) = matte_setup() else {
        return;
    };
    let home = scratch();
    let dir = home.path();
    let club = fixtures.join("club-busy.mp4");
    let project = write_project(
        dir,
        (1080, 1920),
        "cover",
        &[clip_slot(&club, 1.5, json!("cut"))],
    );
    let mut v = saved(&project);
    v["version"] = json!(6);
    v["effects"] = json!([{"effect": "subject-pop", "version": 1, "first": 1, "last": 1,
                           "params": {"background": "dim"}}]);
    std::fs::write(&project, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    let cache = engine_dir.parent().expect("an engine dir has a parent");
    let mut mcp = Mcp::start_env(
        dir,
        &[],
        &[
            ("EIDETIC_CACHE_DIR", cache),
            ("EIDETIC_MODELS_CACHE", &models),
        ],
    );
    let err = mcp
        .call(
            "render",
            json!({"project": project.to_str().unwrap(), "engine": "hyperframes"}),
        )
        .unwrap_err();
    assert!(
        err.contains("effect 1 (subject-pop over slots 1-1): no person at "),
        "{err}"
    );
    assert!(!dir.join("reel.mp4").exists(), "a reel was written");
    assert!(render_litter(dir).is_empty(), "{:?}", render_litter(dir));
}

// -- planning from a recipe (needs ffmpeg and a cached SigLIP base) ----------

/// The models cache holding SigLIP 2 base (`EIDETIC_MODEL=base`), or `None`
/// after saying why. Under `EIDETIC_REQUIRE_PLAN=1` skipping fails instead.
fn plan_setup() -> Option<PathBuf> {
    let required = std::env::var("EIDETIC_REQUIRE_PLAN").is_ok_and(|v| v == "1");
    let skip = |why: String| {
        assert!(!required, "EIDETIC_REQUIRE_PLAN=1, but {why}");
        eprintln!("skipping: {why}");
        None
    };
    if eidetic_ingest::video::ffmpeg().is_none() {
        return skip("ffmpeg is not installed".into());
    }
    let models = match eidetic_core::Config::from_env() {
        Ok(c) => c.paths.models_cache,
        Err(e) => return skip(format!("no models cache: {e}")),
    };
    let snapshot = models
        .join("models--onnx-community--siglip2-base-patch16-256-ONNX/snapshots")
        .join("d1114256522a37ffa257a0a58017348ab0058db2");
    for file in [
        "onnx/vision_model.onnx",
        "onnx/text_model.onnx",
        "tokenizer.json",
    ] {
        if !snapshot.join(file).is_file() {
            return skip(format!(
                "SigLIP 2 base is not cached in {} (EIDETIC_MODEL=base cargo run -p eidetic-cli \
                 -- embed fetches it)",
                models.display()
            ));
        }
    }
    Some(models)
}

/// Run eidetic in `dir` with the cached models, asserting it succeeds.
fn planned(dir: &Path, models: &Path, args: &[&std::ffi::OsStr]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
    cmd.args(args);
    hermetic(&mut cmd, dir);
    cmd.env("EIDETIC_MODELS_CACHE", models);
    let out = cmd.output().expect("run eidetic");
    assert!(
        out.status.success(),
        "eidetic {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// A small synthetic library in `dir`, imported and embedded: four
/// landscape clips and four portrait photos, none with a place name.
fn recipe_library(dir: &Path, models: &Path) {
    // Empty GeoNames files: import geocodes nothing and downloads nothing.
    let geonames = dir.join(".cache/eidetic/geonames");
    std::fs::create_dir_all(&geonames).unwrap();
    for f in ["cities500.txt", "admin1CodesASCII.txt", "countryInfo.txt"] {
        std::fs::write(geonames.join(f), "").unwrap();
    }
    let media = dir.join("media");
    std::fs::create_dir_all(&media).unwrap();
    for (i, src) in [
        "testsrc2=size=1280x720:rate=30",
        "mandelbrot=size=1280x720:rate=30",
        "life=size=1280x720:rate=30:mold=10",
        "cellauto=size=1280x720:rate=30",
    ]
    .iter()
    .enumerate()
    {
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            src,
            "-t",
            "6",
            "-pix_fmt",
            "yuv420p",
            media.join(format!("clip{i}.mp4")).to_str().unwrap(),
        ]);
    }
    for (i, colour) in ["red", "blue", "green", "orange"].iter().enumerate() {
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=size=1080x1350,hue=s=0,drawbox=c={colour}:t=200"),
            "-frames:v",
            "1",
            media.join(format!("photo{i}.jpg")).to_str().unwrap(),
        ]);
    }
    planned(dir, models, &["import".as_ref(), media.as_os_str()]);
    planned(dir, models, &["embed".as_ref()]);
    // Everything was sampled at the current density, so a second run has
    // nothing left to embed.
    let again = planned(dir, models, &["embed".as_ref()]);
    assert!(
        String::from_utf8_lossy(&again.stdout).contains("Nothing to do."),
        "{}",
        String::from_utf8_lossy(&again.stdout)
    );
}

/// The plan's `orientation:` notes in a CLI run's stderr.
fn orientation_notes(stderr: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter(|l| l.starts_with("note: orientation:"))
        .map(str::to_string)
        .collect()
}

/// `eidetic reel --recipe recipes/postcard.json` without the effects
/// engine: the reel renders with ffmpeg and its project is saved, no effect
/// is placed, every use is noted naming `eidetic engine install`, and the
/// cut list is the one the same recipe without its effects plans. Planned
/// with no size, the portrait recipe makes a 1080x1920 reel.
#[test]
fn a_recipe_with_effects_renders_without_the_engine_and_says_why() {
    let Some(models) = plan_setup() else {
        return;
    };
    let home = scratch();
    let dir = home.path();
    recipe_library(dir, &models);
    let run = |args: &[&std::ffi::OsStr]| planned(dir, &models, args);

    let recipe = repo_recipe("postcard.json");
    let reel = dir.join("reel.mp4");
    let out = run(&[
        "reel".as_ref(),
        "--recipe".as_ref(),
        recipe.as_os_str(),
        "--duration".as_ref(),
        "12".as_ref(),
        "-o".as_ref(),
        reel.as_os_str(),
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(reel.is_file(), "no reel was written: {stderr}");
    assert_eq!(size_of(&reel), (1080, 1920), "{stderr}");
    let project = saved(&dir.join("reel.eidetic.json"));
    assert!(project.get("effects").is_none(), "{project}");
    assert_eq!(
        (&project["width"], &project["height"], &project["frame"]),
        (&json!(1080), &json!(1920), &json!("auto")),
        "{project}"
    );
    assert_eq!(orientation_notes(&out.stderr), Vec::<String>::new());
    // The library's landscape clips have no faces: any the portrait reel
    // still uses is counted in one note and marked in the cut list.
    let marked = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.ends_with("[landscape shot letterboxed over a blurred fill]"))
        .count();
    let counted: Vec<usize> = stderr
        .lines()
        .filter_map(|l| l.strip_prefix("note: "))
        .filter_map(|l| l.split_once(" slot(s) are landscape shots in a portrait reel"))
        .map(|(n, _)| n.parse().unwrap())
        .collect();
    let want: Vec<usize> = (marked > 0).then_some(marked).into_iter().collect();
    assert_eq!(counted, want, "{stderr}");
    for want in [
        "note: opening: text-behind-subject or subject-pop (blur) not placed: ",
        "note: calm: punch-in not placed: ",
        "note: drop: shape-split not placed: ",
        "note: closing: punch-in not placed: ",
    ] {
        let line = stderr
            .lines()
            .find(|l| l.starts_with(want))
            .unwrap_or_else(|| panic!("no {want:?} in:\n{stderr}"));
        assert!(line.contains("`eidetic engine install`"), "{line}");
    }

    // The same recipe without its effects plans the same cut.
    let mut bare: Value = serde_json::from_slice(&std::fs::read(&recipe).unwrap()).unwrap();
    bare["recipe"] = json!(1);
    for s in bare["sections"].as_array_mut().unwrap() {
        s.as_object_mut().unwrap().remove("effect");
    }
    let bare_path = dir.join("bare.json");
    std::fs::write(&bare_path, serde_json::to_vec(&bare).unwrap()).unwrap();
    let cut = |recipe: &Path| {
        let out = run(&[
            "reel".as_ref(),
            "--recipe".as_ref(),
            recipe.as_os_str(),
            "--duration".as_ref(),
            "12".as_ref(),
            "--dry-run".as_ref(),
        ]);
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let with = cut(&recipe);
    assert!(with.contains("Cut list for \"Postcard\""), "{with}");
    // The bare copy is a format 1 recipe that keeps `orientation`.
    assert_eq!(bare["orientation"], json!("portrait"));
    assert_eq!(with, cut(&bare_path));
}

/// The size precedence, on the CLI and over MCP: a size the caller gives
/// wins with one note, else the recipe's orientation, else 1920x1080.
#[test]
fn a_recipes_orientation_sizes_the_reel_unless_the_caller_gives_one() {
    let Some(models) = plan_setup() else {
        return;
    };
    let home = scratch();
    let dir = home.path();
    recipe_library(dir, &models);
    let postcard = repo_recipe("postcard.json");
    let squad = repo_recipe("squad.json");

    let dry = |extra: &[&str]| {
        let mut args: Vec<&std::ffi::OsStr> = vec![
            "reel".as_ref(),
            "--recipe".as_ref(),
            postcard.as_os_str(),
            "--duration".as_ref(),
            "12".as_ref(),
            "--dry-run".as_ref(),
        ];
        args.extend(extra.iter().map(std::ffi::OsStr::new));
        planned(dir, &models, &args)
    };
    let notes = orientation_notes(&dry(&["--size", "1920x1080"]).stderr);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(
        notes[0].contains("\"Postcard\" is portrait") && notes[0].contains("1920x1080"),
        "{notes:?}"
    );
    assert_eq!(orientation_notes(&dry(&[]).stderr), Vec::<String>::new());
    assert_eq!(
        orientation_notes(&dry(&["--portrait"]).stderr),
        Vec::<String>::new()
    );

    // The saved project holds the size planned. Squad has no orientation,
    // so it sizes as a prompt reel does: it takes --size, and --portrait
    // beats --size; a --size against Postcard's orientation wins.
    for (n, (recipe, extra, size, noted)) in [
        (&squad, &["--size", "1280x720"][..], (1280, 720), false),
        (
            &squad,
            &["--portrait", "--size", "1280x720"][..],
            (1080, 1920),
            false,
        ),
        (&postcard, &["--size", "1920x1080"][..], (1920, 1080), true),
    ]
    .into_iter()
    .enumerate()
    {
        let output = dir.join(format!("sized{n}.mp4"));
        let mut args: Vec<&std::ffi::OsStr> = vec![
            "reel".as_ref(),
            "--recipe".as_ref(),
            recipe.as_os_str(),
            "--duration".as_ref(),
            "12".as_ref(),
            "-o".as_ref(),
            output.as_os_str(),
        ];
        args.extend(extra.iter().map(std::ffi::OsStr::new));
        let out = planned(dir, &models, &args);
        let project = saved(&output.with_extension("eidetic.json"));
        assert_eq!(
            (&project["width"], &project["height"]),
            (&json!(size.0), &json!(size.1)),
            "{extra:?}"
        );
        let notes = orientation_notes(&out.stderr);
        assert_eq!(notes.len(), usize::from(noted), "{extra:?}: {notes:?}");
    }

    let mut mcp = Mcp::start_env(dir, &[], &[("EIDETIC_MODELS_CACHE", models.as_path())]);
    for (n, (recipe, portrait, size, noted)) in [
        (&postcard, None, "1080x1920", false),
        (&postcard, Some(false), "1920x1080", true),
        (&squad, None, "1920x1080", false),
        (&squad, Some(true), "1080x1920", false),
    ]
    .into_iter()
    .enumerate()
    {
        let output = dir.join(format!("reel{n}.mp4"));
        let mut args = json!({"recipe": recipe, "duration": 12, "output": output});
        if let Some(p) = portrait {
            args["portrait"] = json!(p);
        }
        let out = mcp
            .call("create_reel", args.clone())
            .unwrap_or_else(|e| panic!("{args}: {e}"));
        let p = &out["projects"][0];
        assert_eq!(p["size"], json!(size), "{args}: {out}");
        let notes: Vec<&str> = p["notes"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let ours: Vec<&&str> = notes
            .iter()
            .filter(|n| n.starts_with("orientation:"))
            .collect();
        assert_eq!(ours.len(), usize::from(noted), "{args}: {notes:?}");
        let project = saved(Path::new(p["project"].as_str().unwrap()));
        assert_eq!(project["frame"], json!("auto"), "{args}");
    }
}

/// create_reel plans within after/before and saves the scope in the project
/// and its cut list. The synthetic media carry no capture date, so they
/// count by their import time: today, inside a window a day either side.
#[test]
fn create_reel_saves_the_scope_it_planned_within() {
    let Some(models) = plan_setup() else {
        return;
    };
    let home = scratch();
    let dir = home.path();
    recipe_library(dir, &models);
    let today = chrono::Utc::now().date_naive();
    let (after, before) = (
        (today - chrono::Days::new(1)).to_string(),
        (today + chrono::Days::new(2)).to_string(),
    );
    let mut mcp = Mcp::start_env(dir, &[], &[("EIDETIC_MODELS_CACHE", models.as_path())]);
    let output = dir.join("scoped.mp4");
    let out = mcp
        .call(
            "create_reel",
            json!({"prompt": "a colourful pattern", "duration": 6, "output": output,
                   "after": after, "before": before}),
        )
        .unwrap();
    let want = json!({"after": after, "before": before});
    let p = &out["projects"][0];
    assert_eq!(p["scope"], want, "{out}");
    assert!(!p["slots"].as_array().unwrap().is_empty(), "{out}");
    assert_eq!(saved(&output.with_extension("eidetic.json"))["scope"], want);
}

/// `reel edit --swap N <query>` prints `slot N: old -> new` naming the new
/// clip as the cut list does, by its filename and asset id, never by its
/// path in the library.
#[test]
fn a_query_swap_names_the_new_clip_by_its_filename() {
    let Some(models) = plan_setup() else {
        return;
    };
    let home = scratch();
    let dir = home.path();
    recipe_library(dir, &models);
    let mut mcp = Mcp::start_env(dir, &[], &[("EIDETIC_MODELS_CACHE", models.as_path())]);
    let output = dir.join("swapped.mp4");
    mcp.call(
        "create_reel",
        json!({"prompt": "a colourful pattern", "duration": 6, "output": output}),
    )
    .unwrap();
    drop(mcp);
    let project = output.with_extension("eidetic.json");

    let out = planned(
        dir,
        &models,
        &[
            "reel".as_ref(),
            "edit".as_ref(),
            project.as_os_str(),
            "--swap".as_ref(),
            "1".as_ref(),
            "a black and white test card".as_ref(),
            "--dry-run".as_ref(),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let line = stderr
        .lines()
        .find(|l| l.starts_with("slot 1: "))
        .unwrap_or_else(|| panic!("no swap line in:\n{stderr}"));
    let (_, new) = line.split_once(" -> ").expect("an old -> new line");
    let slot = &saved(&project)["slots"][0];
    let name = slot["filename"]
        .as_str()
        .expect("the swapped slot is named");
    assert!(
        new.starts_with(&format!(
            "{name} (asset {})",
            slot["asset"].as_str().unwrap()
        )),
        "{line}"
    );
    let source = slot["source"].as_str().expect("a slot has a source");
    assert!(!line.contains(source), "{line}");
}

/// `serve --reel` saves edits without authentication, so it refuses a
/// non-loopback bind even with `--expose`, and reads the project before
/// loading any model, so a bad path fails at once.
#[test]
fn serve_reel_binds_loopback_only_and_checks_the_project_first() {
    let home = scratch();
    let dir = home.path();
    let project = dir.join("trip.eidetic.json");
    std::fs::write(&project, "{}").unwrap();
    let out = eidetic(
        dir,
        &[
            "serve",
            "--bind",
            "0.0.0.0:0",
            "--expose",
            "--reel",
            project.to_str().unwrap(),
        ],
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--reel saves edits and has no authentication, so it binds a loopback"),
        "{stderr}"
    );

    let missing = dir.join("missing.eidetic.json");
    let out = eidetic(
        dir,
        &[
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--reel",
            missing.to_str().unwrap(),
        ],
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("failed to read project file"), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("Loading model"), "{stdout}");
}

// ---------------------------------------------------------------------------
// Reel scope (--after / --before / --place)
// ---------------------------------------------------------------------------

/// `search` and `reel` (prompt or recipe) refuse a bad date or an empty
/// window with one message, before any library or model is touched.
#[test]
fn search_and_reel_refuse_a_bad_scope_alike_before_any_model() {
    let home = scratch();
    let dir = home.path();
    let recipe = repo_recipe("trip-montage.json");
    let recipe = recipe.to_str().unwrap();
    for (scope, want) in [
        (
            vec!["--after", "2025-13-01"],
            "invalid --after \"2025-13-01\", expected YYYY-MM-DD",
        ),
        (
            vec!["--before", "2025-01-01", "--after", "2025-03-01"],
            "--before 2025-01-01 must be later than --after 2025-03-01; the date window is empty",
        ),
    ] {
        for command in [
            vec!["search", "x"],
            vec!["reel", "x", "--dry-run"],
            vec!["reel", "--recipe", recipe, "--dry-run"],
        ] {
            let args: Vec<&str> = command.iter().chain(&scope).copied().collect();
            let out = eidetic(dir, &args);
            assert!(!out.status.success(), "{args:?}");
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains(want), "{args:?}: {err}");
        }
    }
    assert_no_model_touched(dir);
    assert!(!dir.join("eidetic.db").exists());
}

/// A scope nothing in the library falls inside fails the plan naming it,
/// for a prompt and for a recipe, with no model loaded.
#[test]
fn a_reel_scoped_to_nothing_fails_naming_the_scope() {
    let home = scratch();
    let dir = home.path();
    seed_mixed_library(dir);
    let recipe = repo_recipe("trip-montage.json");
    let scope = [
        "--after",
        "2000-01-01",
        "--before",
        "2000-02-01",
        "--place",
        "Goa",
    ];
    for command in [
        vec!["reel", "beach", "--dry-run"],
        vec!["reel", "--recipe", recipe.to_str().unwrap(), "--dry-run"],
    ] {
        let args: Vec<&str> = command.iter().chain(&scope).copied().collect();
        let out = eidetic(dir, &args);
        assert!(!out.status.success(), "{args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains(
                "nothing in the library is within the scope (taken on or after 2000-01-01 and \
                 before 2000-02-01, place matching \"Goa\"); nothing was planned"
            ),
            "{args:?}: {err}"
        );
    }
    assert_no_model_touched(dir);
}

/// `four_photos` with `scope` written into the file, as a scoped plan
/// saves it.
fn scoped_photos(dir: &Path, scope: Value) -> PathBuf {
    let project = four_photos(dir);
    let mut v = saved(&project);
    v["scope"] = scope;
    std::fs::write(&project, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
    project
}

/// The cut list's header names a saved scope on the line after its title,
/// and an edit keeps it; an unscoped project prints and saves none.
#[test]
fn reel_edit_prints_the_scope_and_keeps_it() {
    let home = scratch();
    let dir = home.path();
    let goa = json!({"after": "2025-03-01", "before": "2025-04-01", "place": "Goa"});
    for scope in [Some(goa), None] {
        let project = match &scope {
            Some(s) => scoped_photos(dir, s.clone()),
            None => four_photos(dir),
        };
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
        cmd.args(["reel", "edit"])
            .arg(&project)
            .args(["--pin", "1", "--dry-run"]);
        hermetic(&mut cmd, dir);
        let out = cmd.output().expect("run eidetic reel edit");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        let title = lines
            .iter()
            .position(|l| l.starts_with("Cut list for"))
            .expect("a cut list");
        match &scope {
            Some(s) => {
                assert_eq!(
                    lines[title + 1],
                    "Scope: taken on or after 2025-03-01 and before 2025-04-01, place matching \
                     \"Goa\"",
                    "{stdout}"
                );
                assert_eq!(&saved(&project)["scope"], s);
            }
            None => {
                assert!(!stdout.contains("Scope:"), "{stdout}");
                assert!(saved(&project).get("scope").is_none());
            }
        }
    }
    assert_no_model_touched(dir);
}

/// create_reel takes after/before/place: a bad date or an empty window is
/// refused with search_library's wording, and a scope nothing falls inside
/// fails naming it, all before any model loads.
#[test]
fn create_reel_takes_a_scope_and_refuses_bad_ones() {
    let home = scratch();
    let dir = home.path();
    seed_mixed_library(dir);
    let mut mcp = Mcp::start(dir);
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let output = out_dir.join("reel.mp4");
    for (scope, want) in [
        (
            json!({"after": "2025-13-01"}),
            "invalid after \"2025-13-01\", expected YYYY-MM-DD",
        ),
        (
            json!({"after": "2025-03-01", "before": "2025-01-01"}),
            "before 2025-01-01 must be later than after 2025-03-01; the date window is empty",
        ),
        (
            json!({"after": "2000-01-01", "before": "2000-02-01", "place": "Goa"}),
            "nothing in the library is within the scope (taken on or after 2000-01-01 and \
             before 2000-02-01, place matching \"Goa\"); nothing was planned",
        ),
    ] {
        let with_scope = |mut args: Value| {
            let o = args.as_object_mut().unwrap();
            o.extend(scope.as_object().unwrap().clone());
            args
        };
        let err = mcp
            .call(
                "create_reel",
                with_scope(json!({"prompt": "beach", "output": output})),
            )
            .unwrap_err();
        assert!(err.contains(want), "{scope}: {err}");
        // search_library parses dates the same way, in the same words.
        if scope.get("place").is_none() {
            let err = mcp
                .call("search_library", with_scope(json!({"query": "beach"})))
                .unwrap_err();
            assert!(err.contains(want), "{scope}: {err}");
        }
    }
    drop(mcp);
    assert!(listing(&out_dir).is_empty(), "{:?}", listing(&out_dir));
    assert_no_model_touched(dir);
}

/// edit_reel's cut list carries a saved scope (null without one), and a
/// swap on a project whose scope nothing in the library falls inside is
/// refused naming it, changing nothing and loading no model.
#[test]
fn edit_reel_swaps_within_the_saved_scope() {
    let home = scratch();
    let dir = home.path();
    seed_mixed_library(dir);
    let mut mcp = Mcp::start(dir);

    let project = four_photos(dir);
    let out = mcp
        .call("edit_reel", json!({"project": project, "ops": []}))
        .unwrap();
    assert!(out["scope"].is_null(), "{out}");

    let scope = json!({"after": "2000-01-01", "before": "2000-02-01", "place": "Goa"});
    let project = scoped_photos(dir, scope.clone());
    let out = mcp
        .call("edit_reel", json!({"project": project, "ops": []}))
        .unwrap();
    assert_eq!(out["scope"], scope);

    let before = std::fs::read(&project).unwrap();
    let err = mcp
        .call(
            "edit_reel",
            json!({"project": project, "ops": [{"op": "swap", "slot": 1, "query": "beach"}]}),
        )
        .unwrap_err();
    assert!(
        err.contains(
            "nothing in the library is within the scope (taken on or after 2000-01-01 and \
             before 2000-02-01, place matching \"Goa\"); nothing was changed"
        ),
        "{err}"
    );
    assert_eq!(std::fs::read(&project).unwrap(), before);
    drop(mcp);
    assert_no_model_touched(dir);
}

// ---------------------------------------------------------------------------
// Photos at full resolution
// ---------------------------------------------------------------------------

/// Every entry under `dir` with its length and mtime.
fn tree(dir: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut all = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let m = e.metadata().unwrap();
            if m.is_dir() {
                todo.push(e.path());
            }
            all.push((e.path(), m.len(), m.modified().unwrap()));
        }
    }
    all.sort();
    all
}

/// Laplacian variance of the luma of `video`'s first frame.
fn first_frame_detail(video: &Path) -> f64 {
    let (w, h) = size_of(video);
    let out = Command::new(eidetic_ingest::video::ffmpeg().unwrap())
        .args(["-v", "error", "-i"])
        .arg(video)
        .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "gray", "-"])
        .output()
        .unwrap();
    let luma = image::GrayImage::from_raw(w as u32, h as u32, out.stdout).expect("one frame");
    eidetic_ingest::sharpness::laplacian_variance(&luma)
}

/// A project saved before renders read originals names a photo's medium
/// thumbnail as its source. `reel edit` points the slot back at the
/// original of its asset, says so, saves it and renders from it: the frame
/// carries far more detail than the same project rendered from the
/// thumbnail, as one whose asset the library does not know still is.
/// Neither edit writes anything in the library.
#[test]
fn reel_edit_moves_a_legacy_project_from_photo_thumbnails_to_originals() {
    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping: ffmpeg not installed");
        return;
    }
    let home = scratch();
    let dir = home.path();
    let lib = dir.join("library");
    let hex = "5e".repeat(32);
    let hash = eidetic_core::Sha256::from_hex(&hex).unwrap();
    let original = lib
        .join(&hex[..2])
        .join(&hex[2..4])
        .join(format!("{hex}.jpg"));
    std::fs::create_dir_all(original.parent().unwrap()).unwrap();
    // 2 px value noise: detail the 1024 px thumbnail cannot hold.
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "nullsrc=s=1200x900,format=gray,geq=lum='random(1)*255',scale=2400:1800:flags=neighbor",
        "-frames:v",
        "1",
        "-q:v",
        "1",
        original.to_str().unwrap(),
    ]);
    eidetic_ingest::thumbnail::generate_thumbnails(&original, &hash, &lib).unwrap();
    let thumbnail = eidetic_ingest::thumbnail::thumbnail_path(
        &lib,
        &hash,
        eidetic_ingest::thumbnail::ThumbSize::Medium,
    );
    assert!(thumbnail.is_file());

    let config = eidetic_core::Config {
        database_path: dir.join("eidetic.db"),
        paths: eidetic_core::Paths {
            library_dir: lib.clone(),
            models_cache: dir.join("models"),
            cache_dir: dir.join("eidetic-cache"),
        },
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // The photo, and another photo whose hash is not the thumbnail's.
    let other_hex = "6f".repeat(32);
    let assets = [
        (&hex, original.clone()),
        (&other_hex, dir.join("other.jpg")),
    ];
    let ids = rt.block_on(async {
        let pool = eidetic_db::connect(&config).await.unwrap();
        let repo = eidetic_db::AssetsRepo::new(pool.clone());
        let mut ids = Vec::new();
        for (hash, storage_path) in assets {
            let outcome = repo
                .insert_asset(eidetic_db::NewAsset {
                    hash: hash.clone(),
                    original_filename: "noise.jpg".into(),
                    storage_path,
                    file_size: 1,
                    mime_type: Some("image/jpeg".into()),
                    date_taken: None,
                    latitude: None,
                    longitude: None,
                    camera_make: None,
                    camera_model: None,
                    lens_make: None,
                    lens_model: None,
                    focal_length: None,
                    focal_length_35mm: None,
                    aperture: None,
                    shutter: None,
                    iso: None,
                    orientation: None,
                    altitude: None,
                    gps_direction: None,
                    exif_raw: None,
                    country_code: None,
                    country_name: None,
                    admin1: None,
                    place: None,
                    place_distance_m: None,
                    thumbnails_generated: true,
                    duration_secs: None,
                    video_codec: None,
                    pixel_width: None,
                    pixel_height: None,
                })
                .await
                .unwrap();
            ids.push(match outcome {
                eidetic_db::InsertOutcome::Inserted(id) => id,
                eidetic_db::InsertOutcome::Existing(_) => panic!("a fresh database"),
            });
        }
        pool.close().await;
        ids
    });
    let (id, other) = (ids[0], ids[1]);
    let before = tree(&lib);

    // Projects in the old format, each naming the thumbnail: one for the
    // asset, one for an asset the library does not know, one for an asset
    // that is another photo.
    let legacy = |name: &str, asset: Option<String>| {
        let sub = dir.join(name);
        std::fs::create_dir_all(&sub).unwrap();
        let path = write_project(&sub, (720, 1280), "cover", &[photo(&thumbnail, 1.0)]);
        if let Some(asset) = asset {
            let mut p = saved(&path);
            p["slots"][0]["asset"] = json!(asset);
            std::fs::write(&path, serde_json::to_vec_pretty(&p).unwrap()).unwrap();
        }
        path
    };
    let known = legacy("known", Some(id.to_string()));
    let unknown = legacy("unknown", None);
    let edit = |project: &Path| {
        let out = eidetic(dir, &["reel", "edit", project.to_str().unwrap()]);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{stderr}");
        (stderr, saved(project))
    };

    let (stderr, moved) = edit(&known);
    assert_eq!(moved["slots"][0]["source"], json!(original), "{moved}");
    let note = format!(
        "slot 1: renders from its original {} (the project named its medium thumbnail)",
        original.display()
    );
    assert!(stderr.contains(&note), "{stderr}");
    let (stderr, kept) = edit(&unknown);
    assert_eq!(kept["slots"][0]["source"], json!(thumbnail), "{kept}");
    assert!(!stderr.contains("renders from its original"), "{stderr}");
    // Its render says it is still on the thumbnail.
    assert!(
        stderr.contains("slot 1: the project names its medium thumbnail"),
        "{stderr}"
    );
    let (stderr, mismatched) = edit(&legacy("other", Some(other.to_string())));
    assert_eq!(
        mismatched["slots"][0]["source"],
        json!(thumbnail),
        "{mismatched}"
    );
    assert!(!stderr.contains("renders from its original"), "{stderr}");
    assert_eq!(tree(&lib), before, "an edit wrote in the library");

    // Noise this fine loses most of its Laplacian energy in the 1024 px
    // thumbnail; from the original the frame keeps well over twice as much.
    let sharp = first_frame_detail(&dir.join("known/reel.mp4"));
    let soft = first_frame_detail(&dir.join("unknown/reel.mp4"));
    eprintln!(
        "original {sharp:.1}, thumbnail {soft:.1}, ratio {:.2}",
        sharp / soft
    );
    assert!(sharp >= 2.0 * soft, "{sharp:.1} vs {soft:.1}");
}

// ---------------------------------------------------------------------------
// Exact swaps and slips
// ---------------------------------------------------------------------------

/// One library asset for the exact-swap tests: its hash (one hex digit,
/// repeated), its path under the library, MIME type, stored length (None:
/// probed from the file), day taken and place.
type Seed<'a> = (char, &'a str, &'a str, Option<f64>, &'a str, &'a str);

/// Seed `home`'s database with `items`, unembedded, and return their ids.
fn seed_clips(home: &Path, items: &[Seed<'_>]) -> Vec<String> {
    let config = eidetic_core::Config {
        database_path: home.join("eidetic.db"),
        paths: eidetic_core::Paths {
            library_dir: home.join("library"),
            models_cache: home.join("models"),
            cache_dir: home.join("eidetic-cache"),
        },
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let pool = eidetic_db::connect(&config).await.unwrap();
        let repo = eidetic_db::AssetsRepo::new(pool.clone());
        let mut ids = Vec::new();
        for &(byte, path, mime, secs, taken, place) in items {
            let path = home.join("library").join(path);
            let taken = chrono::NaiveDate::parse_from_str(taken, "%Y-%m-%d")
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap()
                .and_utc();
            let asset = eidetic_db::NewAsset {
                hash: byte.to_string().repeat(64),
                original_filename: path.file_name().unwrap().to_string_lossy().into_owned(),
                storage_path: path,
                file_size: 1,
                mime_type: Some(mime.to_string()),
                date_taken: Some(taken),
                latitude: None,
                longitude: None,
                camera_make: None,
                camera_model: None,
                lens_make: None,
                lens_model: None,
                focal_length: None,
                focal_length_35mm: None,
                aperture: None,
                shutter: None,
                iso: None,
                orientation: None,
                altitude: None,
                gps_direction: None,
                exif_raw: None,
                country_code: None,
                country_name: None,
                admin1: None,
                place: Some(place.to_string()),
                place_distance_m: None,
                thumbnails_generated: true,
                duration_secs: secs,
                video_codec: None,
                pixel_width: None,
                pixel_height: None,
            };
            match repo.insert_asset(asset).await.unwrap() {
                eidetic_db::InsertOutcome::Inserted(id) => ids.push(id.to_string()),
                eidetic_db::InsertOutcome::Existing(_) => panic!("fixture hashes are unique"),
            }
        }
        pool.close().await;
        ids
    })
}

/// `reel edit --swap N CLIP@TIME` places that clip from that in-point and
/// `--swap N @TIME` moves only the in-point; the printed cut list names
/// the clip, its id and the in-point. A swap that does not fit is refused
/// with the latest in-point and writes nothing. No model is touched.
#[test]
fn reel_edit_cli_swaps_an_exact_clip_and_slips_it() {
    let home = scratch();
    let dir = home.path();
    let ids = seed_clips(
        dir,
        &[
            (
                'a',
                "a/IMG_2201.MOV",
                "video/quicktime",
                Some(10.0),
                "2023-07-14",
                "Goa",
            ),
            (
                'b',
                "b/IMG_3000.HEIC",
                "image/heic",
                None,
                "2023-07-15",
                "Goa",
            ),
        ],
    );
    let project = four_photos(dir);
    let reel_edit = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_eidetic"));
        cmd.args(["reel", "edit"]).arg(&project).args(args);
        hermetic(&mut cmd, dir);
        cmd.output().expect("run eidetic reel edit")
    };

    let out = reel_edit(&["--swap", "4", "IMG_2201@0:02.5", "--dry-run"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains(&format!(
            "4. IMG_2201.MOV (asset {}) [from 0:02.5, 4.0s]",
            ids[0]
        )),
        "{stdout}"
    );
    let slot = saved(&project)["slots"][3].clone();
    assert_eq!(slot["asset"], json!(ids[0]));
    assert_eq!(slot["kind"], json!("video"));
    assert_eq!(slot["start"], json!(2.5));
    assert_eq!(slot["duration"], json!(4.0), "the slot keeps its length");
    assert_eq!(slot["score"], json!(0.0), "placed by hand");
    assert_eq!(slot["filename"], json!("IMG_2201.MOV"));

    // Plain seconds read the same as m:ss.
    let out = reel_edit(&["--swap", "4", "IMG_2201@3.5", "--dry-run"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(saved(&project)["slots"][3]["start"], json!(3.5));

    let out = reel_edit(&["--swap", "4", "@1.5", "--dry-run"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let slot = saved(&project)["slots"][3].clone();
    assert_eq!(
        (slot["asset"].clone(), slot["start"].clone()),
        (json!(ids[0]), json!(1.5))
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("[from 0:01.5, 4.0s]"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );

    // Refusals exit non-zero and leave the project byte for byte.
    let before = std::fs::read(&project).unwrap();
    for (args, want) in [
        (
            ["--swap", "4", "IMG_2201@7"],
            "the latest in-point is 6.0 s",
        ),
        (["--swap", "4", "IMG_3000@1"], "photos take no in-point"),
        (
            ["--swap", "4", "IMG_9999@1"],
            "no clip matches \"IMG_9999\"",
        ),
        (["--swap", "4", "@soon"], "bad time \"soon\""),
    ] {
        let out = reel_edit(&[args[0], args[1], args[2], "--dry-run"]);
        assert!(!out.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(want), "{args:?}: {stderr}");
        assert_eq!(std::fs::read(&project).unwrap(), before, "{args:?} wrote");
    }

    // A bare name that resolves is exact too: a photo, from no in-point.
    let out = reel_edit(&["--swap", "1", "IMG_3000", "--dry-run"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(saved(&project)["slots"][0]["asset"], json!(ids[1]));
    assert_no_model_touched(dir);
}

/// edit_reel's swap takes {"asset", "start"} with the CLI's resolution and
/// refusals; a refusal leaves every file as it was, and a clip with no
/// stored length is probed (needs ffmpeg for that part).
#[test]
fn edit_reel_swaps_an_exact_clip_by_asset_and_start() {
    let home = scratch();
    let dir = home.path();
    let ids = seed_clips(
        dir,
        &[
            (
                'a',
                "a/IMG_2201.MOV",
                "video/quicktime",
                Some(10.0),
                "2023-07-14",
                "Goa",
            ),
            (
                'b',
                "b/IMG_2201.MOV",
                "video/quicktime",
                Some(12.0),
                "2024-12-25",
                "Manali",
            ),
            (
                'c',
                "c/IMG_4000.MOV",
                "video/quicktime",
                Some(8.0),
                "2023-07-16",
                "Goa",
            ),
            (
                'd',
                "d/LIVE.MOV",
                "video/quicktime",
                None,
                "2023-07-17",
                "Goa",
            ),
        ],
    );
    let project = four_photos(dir);
    let mut mcp = Mcp::start(dir);
    let edit = |mcp: &mut Mcp, ops: Value| {
        mcp.call(
            "edit_reel",
            json!({"project": project.to_str().unwrap(), "ops": ops}),
        )
    };

    let out = edit(
        &mut mcp,
        json!([{"op": "swap", "slot": 4, "asset": "IMG_4000", "start": 2.5}]),
    )
    .unwrap();
    let slot = &out["slots"][3];
    assert_eq!(slot["asset"], json!(ids[2]));
    assert_eq!(slot["filename"], json!("IMG_4000.MOV"));
    assert_eq!(
        (slot["start"].clone(), slot["secs"].clone()),
        (json!(2.5), json!(4.0))
    );
    assert_eq!(slot["score"], json!(0.0));
    assert_eq!(slot["kind"], json!("video"));

    let before: Vec<(PathBuf, Vec<u8>)> = listing(dir)
        .into_iter()
        .map(|name| dir.join(name))
        .filter(|p| p.is_file())
        .map(|p| {
            let bytes = std::fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect();
    for (ops, want) in [
        (
            json!([{"op": "swap", "slot": 4, "asset": "IMG_4000", "start": 5}]),
            "swap 4: in-point 5 s plus slot 4's 4.0 s runs past the end of IMG_4000.MOV (8.0 s); \
             the latest in-point is 4.0 s",
        ),
        (
            json!([{"op": "swap", "slot": 4, "asset": "IMG_2201", "start": 1}]),
            "\"IMG_2201\" matches 2 clips; name one by its asset id:",
        ),
        (
            json!([{"op": "swap", "slot": 4, "asset": "IMG_4000", "query": "beach"}]),
            "give a query, or an asset with an optional start, not both",
        ),
    ] {
        let err = edit(&mut mcp, ops.clone()).unwrap_err();
        assert!(err.contains(want), "{ops}: {err}");
        for (path, bytes) in &before {
            assert_eq!(&std::fs::read(path).unwrap(), bytes, "{ops} wrote {path:?}");
        }
    }
    let err = edit(
        &mut mcp,
        json!([{"op": "swap", "slot": 4, "asset": "IMG_2201", "start": 1}]),
    )
    .unwrap_err();
    for (id, line) in [
        (&ids[0], "IMG_2201.MOV  taken 2023-07-14  Goa  video 10.0 s"),
        (
            &ids[1],
            "IMG_2201.MOV  taken 2024-12-25  Manali  video 12.0 s",
        ),
    ] {
        assert!(err.contains(&format!("{id}  {line}")), "{err}");
    }

    // A slip through MCP: start alone.
    let out = edit(&mut mcp, json!([{"op": "swap", "slot": 4, "start": 1.0}])).unwrap();
    assert_eq!(out["slots"][3]["asset"], json!(ids[2]));
    assert_eq!(out["slots"][3]["start"], json!(1.0));
    assert_no_model_touched(dir);

    if eidetic_ingest::video::ffmpeg().is_none() {
        eprintln!("skipping the probed clip: ffmpeg not installed");
        return;
    }
    // No stored length: the file says it is 3 s, too short for 4 s.
    let live = dir.join("library/d/LIVE.MOV");
    std::fs::create_dir_all(live.parent().unwrap()).unwrap();
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=64x36:rate=30",
        "-t",
        "3",
        "-pix_fmt",
        "yuv420p",
        live.to_str().unwrap(),
    ]);
    let err = edit(
        &mut mcp,
        json!([{"op": "swap", "slot": 4, "asset": ids[3]}]),
    )
    .unwrap_err();
    assert!(
        err.contains("LIVE.MOV is 3.0 s long, shorter than slot 4's 4.0 s"),
        "{err}"
    );
    let out = edit(
        &mut mcp,
        json!([{"op": "swap", "slot": 3, "asset": "live.mov"}]),
    )
    .unwrap();
    assert_eq!(out["slots"][2]["asset"], json!(ids[3]));
    assert_eq!(out["slots"][2]["secs"], json!(3.0));
}

// -- the local screen's verdicts on MCP surfaces ------------------------------

/// What the screen fixtures' model said; it must never reach an MCP reply.
const SCREEN_REASON: &str = "a patient in a hospital ward";

/// The config [`hermetic`] points the binary at.
fn home_config(home: &Path) -> eidetic_core::Config {
    eidetic_core::Config {
        database_path: home.join("eidetic.db"),
        paths: eidetic_core::Paths {
            library_dir: home.join("library"),
            models_cache: home.join("models"),
            cache_dir: home.join("eidetic-cache"),
        },
    }
}

/// Store a screen verdict on each `(asset, score, flags)`, as `eidetic
/// screen` does.
fn store_screens(home: &Path, verdicts: &[(String, u8, &[eidetic_core::screen::Flag])]) {
    let config = home_config(home);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let pool = eidetic_db::connect(&config).await.unwrap();
        let screens = eidetic_db::AssetsRepo::new(pool.clone()).screens();
        for (id, score, flags) in verdicts {
            let verdict = eidetic_core::screen::Verdict {
                screen: eidetic_core::screen::Screen {
                    score: *score,
                    flags: flags.to_vec(),
                },
                reason: SCREEN_REASON.into(),
            };
            let id = eidetic_core::AssetId::from(id.parse::<uuid::Uuid>().unwrap());
            screens
                .store(id, &verdict, "gemma4:12b", "sha256:test")
                .await
                .unwrap();
        }
        pool.close().await;
    });
}

/// Two photo assets in the library, each a real PNG named by its hash as a
/// copy import stores it; returns their (id, path).
fn hashed_photos(home: &Path) -> Vec<(String, PathBuf)> {
    let lib = library(home);
    let config = home_config(home);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let pool = eidetic_db::connect(&config).await.unwrap();
        let repo = eidetic_db::AssetsRepo::new(pool.clone());
        let mut out = Vec::new();
        for (byte, name) in [('d', "ward.png"), ('e', "till.png")] {
            let hash = byte.to_string().repeat(64);
            let path = lib.join(format!("{hash}.png"));
            image::RgbImage::from_pixel(160, 90, image::Rgb([200, 40, 40]))
                .save(&path)
                .unwrap();
            let a = eidetic_db::NewAsset {
                hash,
                original_filename: name.into(),
                storage_path: path.clone(),
                file_size: 1,
                mime_type: Some("image/png".into()),
                date_taken: None,
                latitude: None,
                longitude: None,
                camera_make: None,
                camera_model: None,
                lens_make: None,
                lens_model: None,
                focal_length: None,
                focal_length_35mm: None,
                aperture: None,
                shutter: None,
                iso: None,
                orientation: None,
                altitude: None,
                gps_direction: None,
                exif_raw: None,
                country_code: None,
                country_name: None,
                admin1: None,
                place: None,
                place_distance_m: None,
                thumbnails_generated: false,
                duration_secs: None,
                video_codec: None,
                pixel_width: Some(160),
                pixel_height: Some(90),
            };
            let id = match repo.insert_asset(a).await.unwrap() {
                eidetic_db::InsertOutcome::Inserted(id) => id,
                eidetic_db::InsertOutcome::Existing(_) => panic!("fixture hashes are unique"),
            };
            out.push((id.to_string(), path));
        }
        pool.close().await;
        out
    })
}

/// A cut-list slot carries `screen: {score, flags}` with every private flag
/// folded into `private` and never the reason; an unscreened slot has no
/// key, and a flag slug this build does not know reads as private. An
/// exact swap of a private-flagged asset is placed as asked and noted.
#[test]
fn cut_lists_carry_the_screen_but_not_its_reason() {
    use eidetic_core::screen::Flag;
    let home = scratch();
    let dir = home.path();
    let photos = hashed_photos(dir);
    let (ward, till) = (&photos[0], &photos[1]);
    store_screens(
        dir,
        &[
            (ward.0.clone(), 8, &[Flag::Medical, Flag::Receipt]),
            (till.0.clone(), 2, &[Flag::Receipt]),
        ],
    );
    let project = four_photos(dir);
    let mut p = saved(&project);
    p["slots"][0]["screen"] = json!({"score": 9, "flags": ["nudity", "screenshot"]});
    p["slots"][1]["screen"] = json!({"score": 2, "flags": []});
    p["slots"][3]["screen"] = json!({"score": 7, "flags": ["selfie-with-id"]});
    std::fs::write(&project, serde_json::to_vec_pretty(&p).unwrap()).unwrap();

    let mut mcp = Mcp::start(dir);
    let edit = |mcp: &mut Mcp, ops: Value| {
        mcp.call_raw(
            "edit_reel",
            json!({"project": project.to_str().unwrap(), "ops": ops}),
        )
    };
    let result = edit(&mut mcp, json!([]));
    let text = result["content"][0]["text"].as_str().unwrap().to_string();
    assert_ne!(result["isError"], json!(true), "{text}");
    let out: Value = serde_json::from_str(&text).unwrap();
    let slots = out["slots"].as_array().unwrap();
    assert_eq!(
        slots[0]["screen"],
        json!({"score": 9, "flags": ["screenshot", "private"]})
    );
    assert_eq!(slots[1]["screen"], json!({"score": 2, "flags": []}));
    assert!(slots[2].get("screen").is_none(), "{}", slots[2]);
    assert_eq!(
        slots[3]["screen"],
        json!({"score": 7, "flags": ["private"]})
    );
    assert!(!text.contains("nudity"), "{text}");
    assert!(out["signals"].as_str().unwrap().contains("screen: "));

    // An exact swap brings the private-flagged photo in, as asked.
    let result = edit(
        &mut mcp,
        json!([{"op": "swap", "slot": 3, "asset": ward.0}]),
    );
    let text = result["content"][0]["text"].as_str().unwrap().to_string();
    assert_ne!(result["isError"], json!(true), "{text}");
    let out: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(out["slots"][2]["asset"], json!(ward.0));
    assert_eq!(
        out["slots"][2]["screen"],
        json!({"score": 8, "flags": ["receipt", "private"]})
    );
    assert!(
        text.contains("swap 3: ward.png is flagged private by the screen; placed as asked"),
        "{text}"
    );
    assert!(!text.contains(SCREEN_REASON), "{text}");
    assert!(!text.contains("medical"), "{text}");
    assert!(
        !std::fs::read_to_string(&project)
            .unwrap()
            .contains(SCREEN_REASON)
    );
}

/// No MCP tool, argument or value clears a screen mark: only the owner's
/// `eidetic screen --clear` does.
#[test]
fn mcp_offers_no_way_to_clear_a_mark() {
    fn words(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                for (k, v) in m {
                    if k != "description" && k != "title" {
                        out.push(k.clone());
                        words(v, out);
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|v| words(v, out)),
            Value::String(s) => out.push(s.clone()),
            _ => {}
        }
    }
    let home = scratch();
    let mut mcp = Mcp::start_with(home.path(), &["--allow-previews"]);
    let tools = mcp.request("tools/list", json!({}));
    let tools = tools["tools"].as_array().unwrap();
    assert!(!tools.is_empty());
    for tool in tools {
        let mut seen = vec![tool["name"].as_str().unwrap().to_string()];
        words(&tool["inputSchema"], &mut seen);
        for w in seen {
            let w = w.to_lowercase();
            assert!(
                !["clear", "recheck", "owner", "unflag", "unhide"]
                    .iter()
                    .any(|bad| w.contains(bad)),
                "{}: {w}",
                tool["name"]
            );
        }
    }
}

/// A private mark the owner cleared shows nowhere over MCP: an exact swap
/// places the shot unmarked and preview_sheet shows it. A recheck brings
/// the mark and the refusal back.
#[test]
fn a_cleared_private_shot_shows_no_mark_over_mcp() {
    use eidetic_core::screen::Flag;
    let home = scratch();
    let dir = home.path();
    let photos = hashed_photos(dir);
    let (ward, till) = (&photos[0], &photos[1]);
    store_screens(dir, &[(ward.0.clone(), 8, &[Flag::Medical])]);
    let owner = |flag: &str| {
        let out = eidetic(dir, &["screen", flag, &ward.0]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    owner("--clear");

    let mut mcp = Mcp::start_with(dir, &["--allow-previews"]);
    let swap = |mcp: &mut Mcp| {
        let project = four_photos(dir);
        let result = mcp.call_raw(
            "edit_reel",
            json!({
                "project": project.to_str().unwrap(),
                "ops": [{"op": "swap", "slot": 3, "asset": ward.0}],
            }),
        );
        let text = result["content"][0]["text"].as_str().unwrap().to_string();
        assert_ne!(result["isError"], json!(true), "{text}");
        let out: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(out["slots"][2]["asset"], json!(ward.0));
        (text, out["slots"][2].clone())
    };
    let preview = |mcp: &mut Mcp| {
        let project = write_project(
            dir,
            (320, 180),
            "auto",
            &[photo(&till.1, 2.0), photo(&ward.1, 2.0)],
        );
        mcp.call_raw(
            "preview_sheet",
            json!({"project": project.to_str().unwrap(), "first": 1}),
        )
    };

    let (text, slot) = swap(&mut mcp);
    assert!(slot.get("screen").is_none(), "{slot}");
    assert!(!text.contains("is flagged private by the screen"), "{text}");
    let result = preview(&mut mcp);
    assert!(!result.to_string().contains("flagged private"), "{result}");
    // Without ffmpeg the sheet cannot be built; the refusal above comes first.
    if eidetic_ingest::video::ffmpeg().is_some() {
        sheet(&result);
    }

    owner("--recheck");
    let (text, slot) = swap(&mut mcp);
    assert_eq!(slot["screen"], json!({"score": 8, "flags": ["private"]}));
    assert!(
        text.contains("swap 3: ward.png is flagged private by the screen; placed as asked"),
        "{text}"
    );
    let result = preview(&mut mcp);
    assert_eq!(result["isError"], json!(true), "{result}");
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("slot 2 is flagged private by the screen"),
        "{result}"
    );
}

/// preview_sheet refuses a page with a private-flagged slot before anything
/// is decoded: one whose asset is flagged, and one that claims another
/// asset but whose source file is the flagged asset's.
#[test]
fn preview_sheet_refuses_a_slot_flagged_private() {
    use eidetic_core::screen::Flag;
    let home = scratch();
    let dir = home.path();
    let photos = hashed_photos(dir);
    let (ward, till) = (&photos[0], &photos[1]);
    store_screens(dir, &[(ward.0.clone(), 8, &[Flag::Nudity])]);
    let project = write_project(
        dir,
        (320, 180),
        "auto",
        &[photo(&till.1, 2.0), photo(&ward.1, 2.0)],
    );
    let mut mcp = Mcp::start_with(dir, &["--allow-previews"]);
    let sheet = |mcp: &mut Mcp, first: u32| {
        let result = mcp.call_raw(
            "preview_sheet",
            json!({"project": project.to_str().unwrap(), "first": first}),
        );
        assert_eq!(result["isError"], json!(true), "{result}");
        assert!(image_blocks(&result).is_empty(), "{result}");
        result["content"][0]["text"].as_str().unwrap().to_string()
    };

    // Slot 2 names a random asset but its file is the flagged one's.
    let text = sheet(&mut mcp, 1);
    assert!(
        text.contains("slot 2 is flagged private by the screen"),
        "{text}"
    );
    // By its asset id too.
    let mut p = saved(&project);
    p["slots"][1]["asset"] = json!(ward.0);
    p["slots"][1]["source"] = json!(dir.join("library/elsewhere.png"));
    std::fs::write(&project, serde_json::to_vec_pretty(&p).unwrap()).unwrap();
    let text = sheet(&mut mcp, 2);
    assert!(
        text.contains("slot 2 is flagged private by the screen"),
        "{text}"
    );
    assert!(
        !text.contains("nudity") && !text.contains(SCREEN_REASON),
        "{text}"
    );

    // A page that starts after the private slot is not refused for it.
    let project = write_project(
        dir,
        (320, 180),
        "auto",
        &[photo(&ward.1, 2.0), photo(&till.1, 2.0)],
    );
    let result = mcp.call_raw(
        "preview_sheet",
        json!({"project": project.to_str().unwrap(), "first": 2}),
    );
    assert!(!result.to_string().contains("flagged private"), "{result}");
}

/// `search` shows the screen locally (the mark under `--fields screen`, the
/// full verdict under `--json`), and MCP's search_library carries score and
/// flags with private ones folded and no reason. Needs ffmpeg and a cached
/// SigLIP base.
#[test]
fn search_shows_the_screen_and_mcp_never_gets_the_reason() {
    use eidetic_core::screen::Flag;
    let Some(models) = plan_setup() else { return };
    let home = scratch();
    let dir = home.path();
    let media = dir.join("media");
    std::fs::create_dir_all(&media).unwrap();
    for (i, colour) in ["red", "blue"].iter().enumerate() {
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            &format!("color=c={colour}:s=320x240"),
            "-frames:v",
            "1",
            media.join(format!("photo{i}.jpg")).to_str().unwrap(),
        ]);
    }
    planned(dir, &models, &["import".as_ref(), media.as_os_str()]);
    planned(dir, &models, &["embed".as_ref()]);
    let ids: Vec<String> = {
        let config = home_config(dir);
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let repo = eidetic_db::AssetsRepo::new(eidetic_db::connect(&config).await.unwrap());
            let mut ids = Vec::new();
            for i in 0..2 {
                let hash = eidetic_ingest::hash_file(&media.join(format!("photo{i}.jpg")))
                    .unwrap()
                    .to_string();
                ids.push(repo.find_by_hash(&hash).await.unwrap().unwrap().to_string());
            }
            ids
        })
    };
    store_screens(
        dir,
        &[
            (ids[0].clone(), 8, &[Flag::Medical]),
            (ids[1].clone(), 5, &[Flag::Receipt]),
        ],
    );

    let out = planned(
        dir,
        &models,
        &[
            "search".as_ref(),
            "a colour".as_ref(),
            "--fields".as_ref(),
            "screen".as_ref(),
        ],
    );
    let lines = String::from_utf8_lossy(&out.stdout).to_string();
    let mut marks: Vec<&str> = lines.lines().collect();
    marks.sort();
    assert_eq!(marks, ["junk: receipt", "private"], "{lines}");

    let out = planned(
        dir,
        &models,
        &["search".as_ref(), "a colour".as_ref(), "--json".as_ref()],
    );
    let hits: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        hits.as_array()
            .unwrap()
            .iter()
            .any(|h| h["screen"]["reason"] == json!(SCREEN_REASON)),
        "{hits}"
    );

    let mut mcp = Mcp::start_env(dir, &[], &[("EIDETIC_MODELS_CACHE", &models)]);
    let result = mcp.call_raw("search_library", json!({"query": "a colour"}));
    let text = result["content"][0]["text"].as_str().unwrap().to_string();
    assert_ne!(result["isError"], json!(true), "{text}");
    assert!(
        !text.contains(SCREEN_REASON) && !text.contains("medical"),
        "{text}"
    );
    let hits: Value = serde_json::from_str(&text).unwrap();
    let mut screens: Vec<Value> = hits["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["screen"].clone())
        .collect();
    screens.sort_by_key(|s| s["score"].as_u64());
    assert_eq!(
        screens,
        [
            json!({"score": 5, "flags": ["receipt"]}),
            json!({"score": 8, "flags": ["private"]})
        ]
    );
    drop(mcp);

    // Cleared by the owner, the private photo shows no mark anywhere.
    let out = eidetic(dir, &["screen", "--clear", &ids[0]]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = planned(
        dir,
        &models,
        &[
            "search".as_ref(),
            "a colour".as_ref(),
            "--fields".as_ref(),
            "screen".as_ref(),
        ],
    );
    let lines = String::from_utf8_lossy(&out.stdout).to_string();
    let mut marks: Vec<&str> = lines.lines().collect();
    marks.sort();
    assert_eq!(marks, ["", "junk: receipt"], "{lines}");
    let mut mcp = Mcp::start_env(dir, &[], &[("EIDETIC_MODELS_CACHE", &models)]);
    let hits = mcp
        .call("search_library", json!({"query": "a colour"}))
        .unwrap();
    let hit = hits["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["asset"] == json!(ids[0]))
        .unwrap_or_else(|| panic!("{hits}"))
        .clone();
    assert!(hit.get("screen").is_none(), "{hit}");
}
