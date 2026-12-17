//! Only stage actual data operands. An expression, delimiter or option
//! argument may coincidentally name a protected file. Option validation and
//! command errors still belong to the package.
use super::*;

pub(super) fn plan<'a>(cmd: &str, args: &'a [String]) -> (Vec<&'a str>, bool) {
    let mut files = Vec::new();
    if matches!(cmd, "tr" | "sqlite3") {
        return (files, true);
    }
    let mut named_data = false;
    let mut program = matches!(
        cmd,
        "awk" | "grep" | "egrep" | "fgrep" | "rg" | "sed" | "jq" | "sparql"
    );
    let takes = match cmd {
        "grep" | "egrep" | "fgrep" | "rg" => "efm",
        "sed" => "efi",
        "awk" => "Fvf",
        "head" | "tail" => "nc",
        "cut" => "bcfd",
        "sort" => "tko",
        _ => "",
    };
    let mut args = args.iter().map(String::as_str);
    let mut options = true;
    while let Some(s) = args.next() {
        if options && s == "--" {
            options = false;
            continue;
        }
        if options && s.starts_with('-') && s != "-" {
            match (cmd, s) {
                ("jq", "--arg" | "--argjson") => {
                    args.next();
                    args.next();
                }
                ("jq", "--indent")
                | ("base64", "--wrap" | "-w")
                | ("csvcut", "-c" | "--columns")
                | ("csvcut" | "csvjson", "-d" | "--delimiter")
                | ("diff", "-L" | "--label" | "-U")
                | ("sparql", "--results") => {
                    args.next();
                }
                ("jq", "-f" | "--from-file") | ("sparql", "-q" | "--query") => {
                    files.extend(args.next());
                    program = false;
                }
                ("sparql", "-d" | "--data") => files.extend(args.next()),
                _ if s.starts_with("--") => (),
                _ => {
                    if let Some((i, flag)) = s.char_indices().find(|&(_, c)| takes.contains(c)) {
                        // sed -i takes only an attached backup suffix.
                        if flag == 'i' {
                            continue;
                        }
                        let attached = &s[i + 1..];
                        let value = if attached.is_empty() {
                            args.next()
                        } else {
                            Some(attached)
                        };
                        if matches!(
                            (cmd, flag),
                            ("sort", 'o')
                                | ("awk" | "grep" | "egrep" | "fgrep" | "rg" | "sed", 'f')
                        ) {
                            files.extend(value);
                        }
                        if flag == 'e' || (flag == 'f' && cmd != "cut") {
                            program = false;
                        }
                    }
                }
            }
            continue;
        }
        if cmd == "awk" {
            options = false;
        }
        if program {
            program = false;
        } else if cmd != "awk"
            || !s.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty()
                    && k.bytes().enumerate().all(|(i, b)| {
                        b == b'_' || b.is_ascii_alphabetic() || i > 0 && b.is_ascii_digit()
                    })
            })
        {
            named_data = true;
            files.push(s);
        }
    }
    // A script such as sed -f, or sort's output file, is a lookup but
    // does not replace stdin. A dash among data operands also selects fd 0.
    let stream = !named_data || files.contains(&"-");
    (files, stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn separate_expressions_options_and_path_operands() {
        for (args, files) in [
            ("grep -im 2 -e text -fpat -- -names", "pat -names"),
            ("sed -inever -f script file", "script file"),
            (
                "awk -F: -v a=b -fscript key=var ../input",
                "script ../input",
            ),
            ("sort -t : -nk2 -oout rows", "out rows"),
            ("jq --argjson name 1 -f prog input", "prog input"),
            ("sparql -q file --data graph --results csv", "file graph"),
            ("diff -L label -U 2 - old", "- old"),
            ("head -qn 2 file", "file"),
            ("tr a-z A-Z", ""),
            ("cut -d : -f 1 file", "file"),
            ("csvcut -d , --columns key rows", "rows"),
        ] {
            let argv: Vec<String> = args.split_whitespace().map(String::from).collect();
            assert_eq!(plan(&argv[0], &argv[1..]).0.join(" "), files, "{args}");
        }
    }
}
