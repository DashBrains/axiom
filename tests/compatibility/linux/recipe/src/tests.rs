use alloc::format;
use alloc::string::String;

use super::{
    FixtureRecipe, MAX_CASE_ARGS, MAX_CASES, MAX_ENV_ENTRIES, MAX_FILE_BYTES, MAX_RECIPE_BYTES,
    MAX_TREE_ENTRIES, RecipeEntryKind, RecipeError,
};

const APPLETS_RECIPE: &[u8] = include_bytes!("../../applets.recipe");
const PROBE_RECIPE: &[u8] = include_bytes!("../../probe.recipe");

#[test]
fn parses_shared_applets_and_probe_recipes_and_empty_file_and_deferred_cwd() {
    let applets = FixtureRecipe::parse(APPLETS_RECIPE).expect("valid applets recipe");
    assert_eq!(applets.cwd, "/");
    assert_eq!(applets.umask, 0o022);
    assert_eq!(applets.env.len(), 3);
    assert_eq!(applets.entries.len(), 6);
    assert_eq!(applets.cases.len(), 4);
    assert_eq!(applets.executable, "/bin/busybox");
    assert_eq!(applets.null_device, "/dev/null");
    assert_eq!(applets.entries[5].kind, RecipeEntryKind::File);
    assert_eq!(applets.entries[5].mode, 0o644);
    assert_eq!(applets.entries[5].contents, b"hello from the fixture\n");

    let probe = FixtureRecipe::parse(PROBE_RECIPE).expect("valid probe recipe");
    assert_eq!(probe.cases.len(), 1);
    assert_eq!(probe.cases[0].id, "write-exit");
    assert!(probe.cases[0].args.is_empty());

    let custom = concat!(
        "linux-fixture-v1\n",
        "cwd\t/work\n",
        "umask\t077\n",
        "env\tEMPTY=\n",
        "dir\t0755\t/work\n",
        "file\t0644\t/work/empty\t\n",
        "exe\t0755\t/work/app\n",
        "null\t0666\t/work/null\n",
        "case\tempty-arg\t\n",
    )
    .as_bytes();
    let parsed = FixtureRecipe::parse(custom).expect("valid custom recipe");
    assert_eq!(parsed.cwd, "/work");
    assert_eq!(parsed.env[0].value, "");
    assert_eq!(parsed.entries[1].contents, b"");
    assert_eq!(parsed.cases[0].args, [""]);
}

#[test]
fn rejects_malformed_recipes_and_enforces_every_limit() {
    assert_eq!(
        FixtureRecipe::parse(&vec![b'a'; MAX_RECIPE_BYTES + 1]),
        Err(RecipeError::TooLarge)
    );
    assert_eq!(
        FixtureRecipe::parse(b"linux-fixture-v1"),
        Err(RecipeError::InvalidEncoding)
    );
    assert_eq!(
        FixtureRecipe::parse(b"linux-fixture-v1\r\n"),
        Err(RecipeError::InvalidEncoding)
    );
    assert_eq!(
        FixtureRecipe::parse(b"linux-fixture-v2\n"),
        Err(RecipeError::InvalidHeader)
    );

    let cases: &[(&str, RecipeError)] = &[
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\nfile\t0644\t/a/b\t\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\n",
            RecipeError::MissingParent,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\nfile\t0644\t/f\t0A\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\n",
            RecipeError::InvalidContents,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\nfile\t0644\t/f\t0a0\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\n",
            RecipeError::InvalidContents,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\ndir\t0755\t/..\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\n",
            RecipeError::InvalidPath,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\ndir\t0755\t/bin/\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\n",
            RecipeError::InvalidPath,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\ndir\t755\t/bin\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\n",
            RecipeError::InvalidMode,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\ndir\t0755\t/a\nfile\t0644\t/a\t\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\n",
            RecipeError::DuplicateEntry,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\nexe\t0755\t/e1\nexe\t0755\t/e2\nnull\t0666\t/n\ncase\ta\n",
            RecipeError::DuplicateEntry,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\nexe\t0755\t/e\nnull\t0666\t/n1\nnull\t0666\t/n2\ncase\ta\n",
            RecipeError::DuplicateEntry,
        ),
        (
            "linux-fixture-v1\ncwd\t/missing\numask\t022\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\n",
            RecipeError::MissingRequired,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\nexe\t0755\t/e\nnull\t0666\t/n\n",
            RecipeError::MissingRequired,
        ),
        (
            "linux-fixture-v1\n\ncwd\t/\numask\t022\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\n",
            RecipeError::InvalidRecord,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\nenv\tlower=1\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\n",
            RecipeError::InvalidRecord,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\nenv\tA=1\nenv\tA=2\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\n",
            RecipeError::DuplicateEntry,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\nexe\t0755\t/e\nnull\t0666\t/n\ncase\tBad\n",
            RecipeError::InvalidRecord,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\ncase\ta\n",
            RecipeError::DuplicateEntry,
        ),
        (
            "linux-fixture-v1\ncwd\t/\numask\t022\ndir\t0755\t/d\textra\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\n",
            RecipeError::InvalidRecord,
        ),
    ];
    for &(input, expected) in cases {
        assert_eq!(
            FixtureRecipe::parse(input.as_bytes()),
            Err(expected),
            "recipe: {input:?}"
        );
    }

    let mut many_entries =
        String::from("linux-fixture-v1\ncwd\t/\numask\t022\nexe\t0755\t/e\nnull\t0666\t/n\n");
    for i in 0..(MAX_TREE_ENTRIES - 2) {
        many_entries.push_str(&format!("file\t0644\t/f{i}\t\n"));
    }
    many_entries.push_str("case\ta\n");
    assert!(FixtureRecipe::parse(many_entries.as_bytes()).is_ok());
    let too_many_entries = format!("{many_entries}file\t0644\t/extra\t\n");
    assert_eq!(
        FixtureRecipe::parse(too_many_entries.as_bytes()),
        Err(RecipeError::LimitExceeded)
    );

    let mut many_env = String::from(
        "linux-fixture-v1\ncwd\t/\numask\t022\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta\n",
    );
    for i in 0..MAX_ENV_ENTRIES {
        many_env.push_str(&format!("env\tK{i}=v\n"));
    }
    assert!(FixtureRecipe::parse(many_env.as_bytes()).is_ok());
    let too_many_env = format!("{many_env}env\tEXTRA=1\n");
    assert_eq!(
        FixtureRecipe::parse(too_many_env.as_bytes()),
        Err(RecipeError::LimitExceeded)
    );

    let mut many_cases =
        String::from("linux-fixture-v1\ncwd\t/\numask\t022\nexe\t0755\t/e\nnull\t0666\t/n\n");
    for i in 0..MAX_CASES {
        many_cases.push_str(&format!("case\tc{i}\n"));
    }
    assert!(FixtureRecipe::parse(many_cases.as_bytes()).is_ok());
    let too_many_cases = format!("{many_cases}case\textra\n");
    assert_eq!(
        FixtureRecipe::parse(too_many_cases.as_bytes()),
        Err(RecipeError::LimitExceeded)
    );

    let mut nine_args = String::from(
        "linux-fixture-v1\ncwd\t/\numask\t022\nexe\t0755\t/e\nnull\t0666\t/n\ncase\ta",
    );
    for i in 0..=MAX_CASE_ARGS {
        nine_args.push_str(&format!("\targ{i}"));
    }
    nine_args.push('\n');
    assert_eq!(
        FixtureRecipe::parse(nine_args.as_bytes()),
        Err(RecipeError::LimitExceeded)
    );

    let max_hex = "61".repeat(MAX_FILE_BYTES);
    let max_file = format!(
        "linux-fixture-v1\ncwd\t/\numask\t022\nexe\t0755\t/e\nnull\t0666\t/n\nfile\t0644\t/f\t{max_hex}\ncase\ta\n"
    );
    assert!(FixtureRecipe::parse(max_file.as_bytes()).is_ok());
    let over_file = format!(
        "linux-fixture-v1\ncwd\t/\numask\t022\nexe\t0755\t/e\nnull\t0666\t/n\nfile\t0644\t/f\t{max_hex}61\ncase\ta\n"
    );
    assert_eq!(
        FixtureRecipe::parse(over_file.as_bytes()),
        Err(RecipeError::InvalidContents)
    );
}
