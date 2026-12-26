use super::*;
use crate::fd_util::AT_FDCWD;
use crate::strv::strv_new;

const ENV_FILE_1: &str = concat!(
    "a=a\n",
    "a=b\n",
    "a=b\n",
    "a=a\n",
    "b=b\\\n",
    "c\n",
    "d= d\\\n",
    "e  \\\n",
    "f  \n",
    "g=g\\ \n",
    "h= ąęół\\ śćńźżμ \n",
    "i=i\\"
);
const ENV_FILE_3: &str = concat!(
    "#SPAMD_ARGS=\"-d --socketpath=/var/lib/bulwark/spamd \\\n",
    "#--nouser-config             \\\n",
    "normal1=line\\\n",
    "111\n",
    ";normal=ignored              \\\n",
    "normal2=line222\n",
    "normal ignored               \\\n"
);
const ENV_FILE_4: &str = concat!(
    "# Generated\n",
    "\n",
    "HWMON_MODULES=\"coretemp f71882fg\"\n",
    "\n",
    "# For compatibility reasons\n",
    "\n",
    "MODULE_0=coretemp\n",
    "MODULE_1=f71882fg"
);
const ENV_FILE_6: &str = concat!(
    "a=\\ \\n \\t \\x \\y \\' \n",
    "b= \\$'      \n",
    "c= ' \\n\\t\\$\\`\\\\\n",
    "'   \n",
    "d= \" \\n\\t\\$\\`\\\\\n",
    "\"   \n"
);
const FILE: &str = concat!(
    "one=BAR   \n",
    "# comment\n",
    " # comment \n",
    " ; comment \n",
    "  two   =   bar    \n",
    "invalid line\n",
    "invalid line #comment\n",
    "three = \"333\n",
    "xxxx\"\n",
    "four = \'44\\\"44\'\n",
    "five = \"55\\\"55\" \"FIVE\" cinco   \n",
    "six = seis sechs\\\n",
    " sis\n",
    "seven=\"sevenval\" #nocomment\n",
    "eight=eightval #nocomment\n",
    "export nine=nineval\n",
    "ten=ignored\n",
    "ten=ignored\n",
    "ten=\n",
    "eleven=\\value\n",
    "twelve=\"\\value\"\n",
    "thirteen='\\value'"
);

struct TempDir(String);

impl TempDir {
    fn new() -> Self {
        Self(crate::tmpfile_util::mkdtemp_malloc(None).unwrap())
    }

    fn file(&self, content: &str) -> String {
        let path = format!("{}/file", self.0);
        std::fs::write(&path, content).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn from_shell(file: &str, variable: &str) -> String {
    let script = format!(". {file} && printf %s \"${variable}\"");
    let out = std::process::Command::new("sh")
        .args(["-c", &script])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn assignments_become_an_environment_block() {
    for (data, expected) in [
        (
            ENV_FILE_1,
            &["a=a", "b=bc", "d=de  f", "g=g ", "h=ąęół śćńźżμ", "i=i"][..],
        ),
        ("a=a\\\n", &["a=a"]),
        (ENV_FILE_3, &["normal1=line111", "normal2=line222"]),
        (
            ENV_FILE_4,
            &[
                "HWMON_MODULES=coretemp f71882fg",
                "MODULE_0=coretemp",
                "MODULE_1=f71882fg",
            ],
        ),
        ("a=\nb=", &["a=", "b="]),
        (
            ENV_FILE_6,
            &[
                "a= n t x y '",
                "b=$'",
                "c= \\n\\t\\$\\`\\\\\n",
                "d= \\n\\t$`\\\n",
            ],
        ),
        (
            FILE,
            &[
                "one=BAR",
                "two=bar",
                "three=333\nxxxx",
                "four=44\\\"44",
                "five=55\"55FIVEcinco",
                "six=seis sechs sis",
                "seven=sevenval#nocomment",
                "eight=eightval #nocomment",
                "export nine=nineval",
                "ten=",
                "eleven=value",
                "twelve=\\value",
                "thirteen=\\value",
            ],
        ),
    ] {
        assert_eq!(
            load_env_data(data.as_bytes(), "test").unwrap(),
            expected,
            "{data:?}"
        );
    }
}

#[test]
fn only_clean_utf8_is_accepted() {
    for data in [
        "fo\u{fffe}eo=bar",
        "foo=b\u{ffff}ar",
        "baz=hello world\u{fffe}",
    ] {
        assert_eq!(load_env_data(data.as_bytes(), "test"), Err(Errno::EINVAL));
    }
    assert_eq!(load_env_data(b"a=\xff", "test"), Err(Errno::EINVAL));
}

#[test]
fn writer_parser_and_shell_agree() {
    let dir = TempDir::new();
    let path = format!("{}/env", dir.0);
    for v in [
        "obbardc-laptop",
        "obbardc\\-laptop",
        "obbardc-lap\\top",
        "obbardc-lap\\\\top",
        "double\"quote",
        "single'quote",
        "dollar$dollar",
        "newline\nnewline",
    ] {
        let l = [format!("TEST={v}")];
        write_env_file(
            AT_FDCWD,
            &path,
            &["# header 1", "", "# header 2"],
            &l,
            WriteEnvFileFlags::empty(),
        )
        .unwrap();
        assert_eq!(from_shell(&path, "TEST"), v);
        assert_eq!(load_env_file(&path).unwrap(), l);
        assert_eq!(
            parse_env_file(&path, ["TEST"]).unwrap(),
            [Some(v.to_string())]
        );
    }
    let names: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["env"], "no temporary files stay behind");
}

#[test]
fn values_are_looked_up_by_name() {
    let dir = TempDir::new();
    let path = dir.file(FILE);
    let keys = ["four", "three", "ten", "export nine", "one", "missing"];
    let expected = [
        Some("44\\\"44"),
        Some("333\nxxxx"),
        None,
        Some("nineval"),
        Some("BAR"),
        None,
    ];
    assert_eq!(
        parse_env_file(&path, keys)
            .unwrap()
            .each_ref()
            .map(|v| v.as_deref()),
        expected
    );

    // The descriptor is at the end of the file, which does not matter.
    let mut f = std::fs::File::open(&path).unwrap();
    std::io::Read::read_to_end(&mut f, &mut Vec::new()).unwrap();
    assert_eq!(
        parse_env_file_fd(f.as_fd(), &path, keys)
            .unwrap()
            .each_ref()
            .map(|v| v.as_deref()),
        expected
    );
    assert_eq!(
        parse_env_file("/nonexistent/file", ["a"]),
        Err(Errno::ENOENT)
    );
}

#[test]
fn lines_are_continued_like_in_the_shell() {
    let dir = TempDir::new();
    let path = dir.file(concat!(
        "one=BAR\\\n",
        "\\ \\ \\ \\ VAR\\\n",
        "\\\tGAR\n",
        "#comment\n",
        "two=\"bar\\\n",
        "    var\\\n",
        "\tgar\"\n",
        "#comment\n",
        "tri=\"bar \\\n",
        "    var \\\n",
        "\tgar \"\n"
    ));
    let expected = [
        ("one", "BAR    VAR\tGAR"),
        ("two", "bar    var\tgar"),
        ("tri", "bar     var \tgar "),
    ];
    let l = load_env_file(&path).unwrap();
    assert_eq!(l, expected.map(|(k, v)| format!("{k}={v}")));
    for (k, v) in expected {
        assert_eq!(from_shell(&path, k), v);
    }
    write_env_file(
        AT_FDCWD,
        &path,
        &[] as &[&str],
        &l,
        WriteEnvFileFlags::empty(),
    )
    .unwrap();
    assert_eq!(load_env_file(&path).unwrap(), l);
}

#[test]
fn merging_expands_variables() {
    let dir = TempDir::new();
    let path = dir.file(concat!(
        "one=1   \n",
        "twelve=${one}2\n",
        "twentyone=2${one}\n",
        "one=2\n",
        "twentytwo=2${one}\n",
        "xxx_minus_three=$xxx - 3\n",
        "xxx=0x$one$one$one\n",
        "yyy=${one:-fallback}\n",
        "zzz=${one:+replacement}\n",
        "zzzz=${foobar:-${nothing}}\n",
        "zzzzz=${nothing:+${nothing}}\n"
    ));
    let mut a = Vec::new();
    for minus_three in ["xxx_minus_three= - 3", "xxx_minus_three=0x222 - 3"] {
        merge_env_file(&mut a, &path).unwrap();
        a.sort();
        let expected = [
            "one=2",
            "twelve=12",
            "twentyone=21",
            "twentytwo=22",
            "xxx=0x222",
            minus_three,
            "yyy=2",
            "zzz=replacement",
            "zzzz=",
            "zzzzz=",
        ];
        assert_eq!(a, expected);
    }
}

#[test]
fn merging_skips_invalid_assignments() {
    let dir = TempDir::new();
    let path = dir.file(concat!(
        "unset one   \n",
        "unset one=   \n",
        "unset one=1   \n",
        "one   \n",
        "one =  \n",
        "one two =\n",
        "\x20two=\n",
        "#comment=comment\n",
        ";comment2=comment2\n",
        "#\n",
        "\n\n"
    ));
    let mut a = Vec::new();
    merge_env_file(&mut a, &path).unwrap();
    assert!(a.is_empty(), "{a:?}");
}

#[test]
fn pairs_alternate() {
    let data = b"NAME=\"Arch Linux\"\nID=arch\nPRETTY_NAME=x\nPRETTY_NAME=\"Arch Linux\"\nEMPTY=\n";
    let expected = [
        "NAME",
        "Arch Linux",
        "ID",
        "arch",
        "PRETTY_NAME",
        "Arch Linux",
        "EMPTY",
        "",
    ];
    assert_eq!(
        load_env_data_pairs(data, "test").unwrap(),
        strv_new(expected)
    );
}

#[test]
fn files_with_nul_bytes_are_refused() {
    let dir = TempDir::new();
    let path = dir.file("A=1\nB=2\x003\nC=3\n");
    let mut env = Vec::new();
    assert_eq!(merge_env_file(&mut env, &path), Err(Errno::EBADMSG));
    assert!(env.is_empty());
    assert_eq!(load_env_file(&path), Err(Errno::EBADMSG));
    assert_eq!(parse_env_file(&path, ["A"]), Err(Errno::EBADMSG));
    let f = std::fs::File::open(&path).unwrap();
    assert_eq!(load_env_file_fd(f.as_fd(), &path), Err(Errno::EBADMSG));
}
