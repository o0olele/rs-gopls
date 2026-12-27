//! Shared by the stdio test and the in-process release benchmark.
use std::fmt::Write;

pub const CALLER: &str = "package main\n\ntype S struct{ val, x uint32 }\nfunc main() {\n\tvar value uint32\n\t_ = value\n\t_ = S{\n\t\tva\n\t}\n}\n";
pub const SMALL: &str = "package model\nvar ValueSmall uint32\n";
pub const MODULE: &str = "module example.test/bench\n\ngo 1.24\n";
pub const IMPORT: &str = "example.test/bench/model";
pub const CURSOR: (u32, u32) = (7, 4);
pub const MIB: usize = 1024 * 1024;
pub const RECORDS: usize = 560;
pub const CONSTANTS: usize = 20_000;

pub fn targets() -> Vec<String> {
    let mut names = vec!["ValueProbe".to_owned(), "ValidateProbe".to_owned()];
    names.extend((1..=18).map(|i| format!("ValueProbe{i:02}")));
    names
}

// As in shared_disk/large_core_tests.rs, change declaration density independently
// of file length. The padding lives entirely in a skipped function body.
pub fn generated(records: usize, constants: usize, bytes: usize) -> String {
    let mut text = String::with_capacity(bytes);
    text.push_str("// Code generated for completion tests. DO NOT EDIT.\npackage model\n");
    text.push_str("// ValueProbe is the first documented probe.\nvar ValueProbe uint32\n");
    text.push_str("// ValidateProbe returns a value.\nfunc ValidateProbe() uint32 { return 1 }\n");
    text.push_str("// Probe group.\nvar (\n");
    for i in 1..=18 {
        writeln!(
            text,
            "\t// ValueProbe{i:02} is a grouped probe.\n\tValueProbe{i:02} uint32 // tail {i:02}"
        )
        .unwrap();
    }
    text.push_str(")\nvar OtherValue uint32\nvar VerifyAccount uint32\nvar valuePrivate uint32\ntype Item struct{}\n");
    for i in 0..records {
        writeln!(text, "type Record{i:03} struct {{").unwrap();
        for j in 0..96 {
            writeln!(text, "\tField{j:02} map[string][]*Item").unwrap();
        }
        writeln!(text, "}}\nfunc (*Record{i:03}) Count() int {{ return 96 }}").unwrap();
    }
    text.push_str("const (\n");
    for i in 0..constants {
        writeln!(text, "\tCode{i:04} = {i}").unwrap();
    }
    text.push_str(")\nfunc payload() {\n/*\n");
    let suffix = "\n*/\n}\n";
    let remaining = bytes.checked_sub(text.len() + suffix.len()).unwrap();
    const PAD: &str = "generated payload ............................................\n";
    for _ in 0..remaining / PAD.len() {
        text.push_str(PAD);
    }
    text.push_str(&PAD[..remaining % PAD.len()]);
    text.push_str(suffix);
    assert_eq!(text.len(), bytes);
    text
}

pub const VALUES_IMPORT: &str = "example.test/bench/values";
pub const DIVERSE_SEED: u32 = 0x2626_1212;
pub const DIVERSE_CALLER: &str = "package main\n\ntype S struct{ val, x uint32 }\ntype Holder struct{ val S }\nfunc main() {\n\tvar value uint32\n\t_ = value\n\t_ = S{\n\t\tva\n\t}\n}\n";
pub const DIVERSE_CURSOR: (u32, u32) = (8, 4);
pub const COMPLEX_NAMES: [&str; 9] = [
    "ValueConfig",
    "ValueAlias",
    "ValueCount",
    "ValueObj",
    "ValueLimit",
    "NewValue",
    "Values",
    "ValuePtr",
    "ValueFrom",
];

pub fn doc_targets() -> Vec<String> {
    (0..20).map(|n| format!("ValueDoc{n:02}")).collect()
}

// Keep the package prefix "va" so that NewValue is selected too. Private
// filler declarations don't consume the auto-import delivery budget.
pub fn diverse(records: usize, bytes: usize, varied: bool, complex: bool) -> String {
    let mut text = String::with_capacity(bytes);
    text.push_str("// Code generated for completion tests. DO NOT EDIT.\npackage values\n");
    if complex {
        text.push_str("type ValueConfig struct{ ID uint32 }\ntype ValueAlias = ValueConfig\ntype ValueCount uint32\nvar ValueObj ValueConfig\nconst ValueLimit ValueCount = 7\nfunc NewValue() *ValueConfig { return &ValueConfig{} }\nfunc Values() []uint32 { return nil }\nfunc ValuePtr() *uint32 { return nil }\nfunc ValueFrom(x map[string]*ValueConfig) uint32 { return 1 }\n");
    } else {
        for name in COMPLEX_NAMES {
            writeln!(text, "var {name} uint32").unwrap();
        }
    }
    for name in doc_targets() {
        writeln!(
            text,
            "// {name} has independent documentation.\nvar {name} uint32"
        )
        .unwrap();
    }
    // Pair identical layouts with varied ones, keeping the quantity of
    // declarations and initializer elements independent of the match set.
    let mut state = DIVERSE_SEED;
    let mut next = || {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        state
    };
    let types = [
        "map[string][]*uint32",
        "[]*uint32",
        "[8]uint64",
        "string",
        "*uint32",
    ];
    for i in 0..records {
        let layout = if varied { i } else { 0 };
        writeln!(text, "type record{i:03} struct {{").unwrap();
        for j in 0..96 {
            let random = next() as usize;
            let ty = types[if varied {
                random % types.len()
            } else {
                j % types.len()
            }];
            writeln!(
                text,
                "\tF{layout:03}_{j:03} {ty} \x60json:\"r{layout:03}_{j:03},omitempty\"\x60"
            )
            .unwrap();
        }
        writeln!(
            text,
            "}}\ntype api{i:03} interface {{ Get{layout:03}(x uint32) *record{layout:03} }}"
        )
        .unwrap();
        writeln!(
            text,
            "func lookup{i:03}() (r *record{layout:03}) {{ return nil }}"
        )
        .unwrap();
    }
    // Fill nearly the entire remaining file with real composite expressions.
    // Reusing the payload index makes the control tails byte-identical.
    let mut batch = 0;
    while text.len() + 16 * 1024 < bytes {
        let id = if varied { batch } else { 0 };
        for (n, ty) in ["[48]string", "[]string", "map[uint32]string"]
            .iter()
            .enumerate()
        {
            writeln!(text, "var data{batch:04}_{n} = {ty}{{").unwrap();
            for k in 0..48 {
                if n == 2 {
                    write!(text, "{k}: ").unwrap();
                }
                writeln!(text, "\"{id:04}-{k:02}-abcdefghijklmnopqrstuvwxyz-ABCDEFGHIJKLMNOPQRSTUVWXYZ-0123456789\",").unwrap();
            }
            text.push_str("}\n");
        }
        batch += 1;
    }
    text.push_str("func padding() { /*");
    let suffix = "*/ }\n";
    let pad = bytes.checked_sub(text.len() + suffix.len()).unwrap();
    text.extend(std::iter::repeat_n(' ', pad));
    text.push_str(suffix);
    assert_eq!(text.len(), bytes);
    text
}

// Used by the in-process parser regression tests.
#[allow(dead_code)]
pub const BROKEN_DECLARATIONS: [&str; 4] = [
    "var Broken = (1 + )",
    "type Broken struct { F [] }",
    "type Broken interface { Read(x [] ) }",
    "var Broken = []int{1, (2 + ), 3}",
];

pub const FIELD_BYTES: usize = 10_466_376;
pub const INIT_DECLS: &str = r#"
const ValueInt = 42
const ValueFloat = 3.5
const ValueBool = true
const ValueText = "ok"
const ValueConverted = uint32(7)
const ValueNegative = -42
var ValueVariable = 42
var ValueFloating = 2.5
var ValueString = "text"
var ValueBoolean = false
var ValueUnary = -7
var ValueCast = uint32(7)
var ValueNamedCast = ValueCount(8)
var ValueStruct = ValueConfig{}
var ValueAddress = &ValueConfig{}
var ValueSlice = []uint32{1}
var ValueMap = map[string]int{"k": 1}
var internalNumber uint32
var ValueLocal = internalNumber
var ValueAddr = &internalNumber
var internalPtr *uint32
var ValueRef = *internalPtr
var privateLiteral = 11
var privateText = "local"
var privateCast = ValueCount(7)
var ValueLiteralRef = privateLiteral
var ValueStringRef = privateText
var ValueCastRef = privateCast
"#;

// Same byte count as the PID 7232 dependency. Use distinct public methods,
// varying field tags and array lengths to prevent repeated-tail dedup alone
// from hiding the cost of thousands of independent omissions.
pub fn many_intervals() -> String {
    const N: usize = 2688;
    let mut text = diverse(1, 16 * 1024, true, true);
    text.push_str(INIT_DECLS);
    let head = text.len();
    for i in 0..N {
        writeln!(text, "type row{i} struct {{").unwrap();
        for j in 0..40 {
            writeln!(
                text,
                "Field{j} map[string][]uint32 \x60json:\"row{i}_{j}\"\x60"
            )
            .unwrap();
        }
        writeln!(text, "}}\nvar table{i} = [{}]string{{", i + 16).unwrap();
        for j in 0..16 {
            writeln!(
                text,
                "\"{i}_{j}_abcdefghijklmnopqrstuvwxyz_ABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789\","
            )
            .unwrap();
        }
        writeln!(
            text,
            "}}\nfunc (r *row{i}) Read{i}() int {{ return len(r.Field0) /*"
        )
        .unwrap();
        let end = head + (FIELD_BYTES - head) * (i + 1) / N;
        let pad = end.checked_sub(text.len() + 5).unwrap();
        text.extend(std::iter::repeat_n(' ', pad));
        text.push_str("*/ }\n");
    }
    assert_eq!(text.len(), FIELD_BYTES);
    text
}
