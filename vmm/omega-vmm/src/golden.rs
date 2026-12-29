//! Goldens: what the guest has been given since before some change, as text
//! in `golden/`, that no change of the code alone may alter. Each is of
//! sections, a line `== NAME` and what follows it.

use std::fmt::Write;

/// Compares `actual`, sections by name, with `golden`, and names each that
/// differs, with its text as it now is.
pub(crate) fn check(golden: &str, actual: &[(String, String)]) {
    let golden: Vec<(&str, &str)> = (golden.split("== ").skip(1))
        .map(|section| section.split_once('\n').unwrap())
        .collect();
    let mut wrong = String::new();
    for (name, text) in actual {
        match golden.iter().find(|(n, _)| n == name) {
            Some((_, was)) if was == text => {}
            Some(_) => write!(wrong, "== {name}\n{text}").unwrap(),
            None => write!(wrong, "== {name}\n(new)\n{text}").unwrap(),
        }
    }
    for (name, _) in &golden {
        if !actual.iter().any(|(n, _)| n == name) {
            write!(wrong, "== {name}\n(gone)\n").unwrap();
        }
    }
    assert!(wrong.is_empty(), "these differ from the golden:\n{wrong}");
}

/// `bytes` in lines of 16, each after its offset; all zeros has no line.
pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::new();
    for (i, line) in bytes.chunks(16).enumerate() {
        if line.iter().any(|b| *b != 0) {
            write!(out, "{:05x}:", i * 16).unwrap();
            for b in line {
                write!(out, " {b:02x}").unwrap();
            }
            let text = line.iter().map(|b| match b {
                b' '..=b'~' => char::from(*b),
                _ => '.',
            });
            let pad = 3 * (16 - line.len());
            writeln!(out, "{:pad$}  {}", "", text.collect::<String>().trim_end()).unwrap();
        }
    }
    out
}

#[test]
fn a_difference_is_named() {
    let section = |name: &str, bytes: &[u8]| (name.to_owned(), hex(bytes));
    let golden = "== A\n00000: 41 00  A.\n== B\n00000: 42 00  B.\n";
    let golden = golden.replace(" 00  ", &format!(" 00{}  ", " ".repeat(42)));
    let (a, b) = (section("A", b"A\0"), section("B", b"B\0"));
    check(&golden, &[a.clone(), b]);
    let differ = |actual: &[(String, String)]| {
        let e = std::panic::catch_unwind(|| check(&golden, actual)).unwrap_err();
        e.downcast::<String>().unwrap()
    };
    let e = differ(&[a.clone(), section("B", b"C\0")]);
    assert!(e.contains("== B\n00000: 43") && !e.contains("== A"), "{e}");
    assert!(differ(&[a]).contains("== B\n(gone)"));
}
