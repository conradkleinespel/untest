use clap::Parser;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use syn::Item;
use syn::spanned::Spanned;
use walkdir::WalkDir;

#[derive(Debug, thiserror::Error)]
enum UntestError {
    #[error("failed to walk directory: {0}")]
    Walk(#[from] walkdir::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to parse rust source: {0}")]
    Parse(#[from] syn::Error),
    #[error("failed to compute relative path for {path:?}")]
    StripPrefix {
        path: PathBuf,
        #[source]
        source: std::path::StripPrefixError,
    },
    #[error("output directory is required unless --in-place is set")]
    MissingOutput,
}

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Cli {
    /// Input directory
    pub input: PathBuf,

    /// Output directory
    #[arg(required_unless_present = "in_place", conflicts_with = "in_place")]
    pub output: Option<PathBuf>,

    /// Strip tests in place instead of writing to an output directory
    #[arg(short, long)]
    pub in_place: bool,

    /// Paths to exclude (relative to input directory or absolute)
    #[arg(short, long)]
    pub exclude: Vec<String>,
}

#[cfg_attr(test, mockall::automock)]
trait TreeWriter {
    fn create_directory(&mut self, relative_path: &Path) -> Result<(), UntestError>;
    fn write_file(&mut self, relative_path: &Path, content: &[u8]) -> Result<(), UntestError>;
    fn copy_file(&mut self, relative_path: &Path) -> Result<(), UntestError>;
}

struct CopyWriter {
    input_root: PathBuf,
    output_root: PathBuf,
}

impl TreeWriter for CopyWriter {
    fn create_directory(&mut self, relative_path: &Path) -> Result<(), UntestError> {
        fs::create_dir_all(self.output_root.join(relative_path))?;
        Ok(())
    }

    fn write_file(&mut self, relative_path: &Path, content: &[u8]) -> Result<(), UntestError> {
        let output_path = self.output_root.join(relative_path);
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&output_path, content)?;
        Ok(())
    }

    fn copy_file(&mut self, relative_path: &Path) -> Result<(), UntestError> {
        let input_path = self.input_root.join(relative_path);
        let output_path = self.output_root.join(relative_path);
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&input_path, &output_path)?;
        Ok(())
    }
}

struct InPlaceWriter {
    root: PathBuf,
}

impl TreeWriter for InPlaceWriter {
    fn create_directory(&mut self, _relative_path: &Path) -> Result<(), UntestError> {
        Ok(())
    }

    fn write_file(&mut self, relative_path: &Path, content: &[u8]) -> Result<(), UntestError> {
        fs::write(self.root.join(relative_path), content)?;
        Ok(())
    }

    fn copy_file(&mut self, _relative_path: &Path) -> Result<(), UntestError> {
        Ok(())
    }
}

fn main() -> Result<(), UntestError> {
    let cli = Cli::parse();

    match (cli.in_place, cli.output) {
        (true, _) => {
            println!("Stripping tests in place in {:?}", cli.input);
            let mut writer = InPlaceWriter {
                root: cli.input.clone(),
            };
            strip_tree(&cli.input, &mut writer, &cli.exclude)?;
        }
        (false, Some(output_dir)) => {
            println!("Stripping tests from {:?} to {:?}", cli.input, output_dir);
            fs::create_dir_all(&output_dir)?;
            let mut writer = CopyWriter {
                input_root: cli.input.clone(),
                output_root: output_dir,
            };
            strip_tree(&cli.input, &mut writer, &cli.exclude)?;
        }
        (false, None) => return Err(UntestError::MissingOutput),
    }

    println!("Test stripping complete");
    Ok(())
}

fn strip_tree<W: TreeWriter>(
    input_dir: &Path,
    writer: &mut W,
    excludes: &[String],
) -> Result<(), UntestError> {
    for entry in WalkDir::new(input_dir)
        .into_iter()
        .filter_entry(|e| should_include_entry(e.path(), input_dir, excludes))
    {
        let entry = entry?;
        let path = entry.path();
        println!("Entry {:?}", entry);

        let relative_path = path
            .strip_prefix(input_dir)
            .map_err(|source| UntestError::StripPrefix {
                path: path.to_path_buf(),
                source,
            })?;

        if path.is_dir() {
            writer.create_directory(relative_path)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let content = fs::read_to_string(path)?;
            let stripped = strip_test_file(&content)?;
            writer.write_file(relative_path, stripped.as_bytes())?;
        } else {
            writer.copy_file(relative_path)?;
        }
    }
    Ok(())
}

fn should_include_entry(entry: &Path, input_dir: &Path, excludes: &[String]) -> bool {
    if entry
        .components()
        .any(|c| c.as_os_str().to_string_lossy() == ".git")
    {
        return false;
    }

    let relative_path = entry.strip_prefix(input_dir).unwrap_or(entry);
    let relative_path_str = relative_path.to_string_lossy();
    let path_str = entry.to_string_lossy();

    for exclude in excludes {
        if let Some(pattern) = exclude.strip_prefix('/') {
            if relative_path_str == pattern
                || relative_path_str.starts_with(&format!("{}/", pattern))
            {
                return false;
            }
        } else {
            // Relative-style path: check if it's contained anywhere in the path
            if path_str.contains(exclude) {
                return false;
            }
        }
    }

    true
}

fn strip_test_file(content: &str) -> Result<String, UntestError> {
    let file = syn::parse_file(content)?;
    let lines_to_remove = get_lines_to_remove(&file);
    Ok(apply_line_removals(content, &lines_to_remove))
}

fn get_lines_to_remove(file: &syn::File) -> Vec<(usize, usize)> {
    let mut lines_to_remove: Vec<(usize, usize)> = Vec::new();

    for item in &file.items {
        if let Some(attrs) = get_item_attrs(item)
            && has_cfg_test(attrs)
        {
            // Get the span of this item
            let start = item.span().start();
            let end = item.span().end();
            lines_to_remove.push((start.line, end.line));
        }
    }
    lines_to_remove
}

fn apply_line_removals(content: &str, lines_to_remove: &[(usize, usize)]) -> String {
    let mut result_lines: Vec<String> = Vec::new();
    let lines: Vec<&str> = content.lines().collect();
    let mut skip_until_line: Option<usize> = None;

    for (idx, line) in lines.iter().enumerate() {
        let line_num = idx + 1; // 1-indexed like syn

        // Check if we're in a skip range
        if let Some(skip_until) = skip_until_line {
            if line_num <= skip_until {
                continue;
            }
            skip_until_line = None;
        }

        // Check if this line starts a removal range
        for (start, end) in lines_to_remove {
            if line_num == *start {
                // Also look backwards for attribute lines
                let mut first_attr_line = line_num;
                for i in (0..idx).rev() {
                    let prev_line = lines[i].trim();
                    if prev_line.starts_with("#[") || prev_line.starts_with("#![") {
                        first_attr_line = i + 1;
                    } else if prev_line.is_empty() {
                        continue;
                    } else {
                        break;
                    }
                }

                // Remove lines from result_lines if they were already added
                while let Some(last_line_num) = result_lines.len().checked_add(0) {
                    if last_line_num >= first_attr_line {
                        result_lines.pop();
                    } else {
                        break;
                    }
                }

                skip_until_line = Some(*end);
                break;
            }
        }

        if skip_until_line.is_none() {
            result_lines.push(line.to_string());
        }
    }

    // Remove any starting newlines, this can happen if the file started with test code
    loop {
        if let Some(line) = result_lines.first()
            && line.is_empty()
        {
            result_lines = result_lines.split_off(1);
        } else {
            break;
        }
    }

    // Add ending newline back if it was in the original content
    let mut result = result_lines.join("\n");
    if content.ends_with('\n') && !result.ends_with('\n') {
        result.push('\n');
    }

    result
}

fn get_item_attrs(item: &Item) -> Option<&[syn::Attribute]> {
    Some(match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        Item::Verbatim(_) => return None,
        _ => return None,
    })
}

fn has_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if attr.path().is_ident("test") {
            return true;
        }

        if attr.path().is_ident("cfg")
            && let Ok(meta) = attr.parse_args::<syn::Expr>()
            && expr_contains_test(&meta)
        {
            return true;
        }
        if attr.path().is_ident("cfg_attr") {
            let mut is_test = false;
            let _ = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("test") {
                    is_test = true;
                }
                Ok(())
            });

            // Fallback for simple string check if parse_nested_meta didn't find it
            if !is_test {
                use quote::ToTokens;
                let tokens = attr.to_token_stream().to_string();
                if tokens.contains("test") {
                    is_test = true;
                }
            }

            if is_test {
                return true;
            }
        }

        false
    })
}

fn expr_contains_test(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Paren(paren) => expr_contains_test(&paren.expr),
        syn::Expr::Path(path) => {
            if let Some(ident) = path.path.get_ident() {
                ident == "test"
            } else {
                false
            }
        }
        syn::Expr::Binary(binary) => {
            expr_contains_test(&binary.left) || expr_contains_test(&binary.right)
        }
        syn::Expr::Call(call) => {
            if let syn::Expr::Path(path) = &*call.func
                && let Some(ident) = path.path.get_ident()
                && (ident == "all" || ident == "any" || ident == "not")
            {
                return call.args.iter().any(expr_contains_test);
            }
            false
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_strip_simple_test_fn() {
        let input = r#"fn production_code() {}

#[test]
fn test_something() {
    assert!(true);
}
"#;
        let output = strip_test_file(input).unwrap();
        assert_eq!(output, "fn production_code() {}\n");
    }

    #[test]
    fn test_strip_code_with_newlines_in_multiline_string() {
        let input = r##"fn production_code() {
    let multiline_string = r#"
        The multiple newlines need to be preserved.




        Yes, they need to be.
    "#;
    println!("{}", multiline_string);
}

#[test]
fn test_something() {
    assert!(true);
}
"##;
        let output = strip_test_file(input).unwrap();
        assert_eq!(
            output,
            "fn production_code() {\n    let multiline_string = r#\"\n        The multiple newlines need to be preserved.\n\n\n\n\n        Yes, they need to be.\n    \"#;\n    println!(\"{}\", multiline_string);\n}\n"
        );
    }

    #[test]
    fn test_strip_cfg_test_mod() {
        let input = r#"fn production_code() {}

#[cfg(test)]
mod tests {
    #[test]
    fn test_foo() {}
}
"#;
        let output = strip_test_file(input).unwrap();
        assert_eq!(output, "fn production_code() {}\n");
    }

    #[test]
    fn test_preserve_production_code() {
        let input = r#"fn main() {
    println!("Hello, world!");
}

#[cfg(test)]
mod tests {
    #[test]
    fn it_works() {
        assert_eq!(2 + 2, 4);
    }
}

fn another_func() {}
"#;
        let output = strip_test_file(input).unwrap();
        assert_eq!(
            output,
            "fn main() {\n    println!(\"Hello, world!\");\n}\n\n\nfn another_func() {}\n"
        );
    }

    #[test]
    fn test_should_include_entry() {
        let input_dir = Path::new("/base");
        let excludes = vec![
            "/target".to_string(),
            "/target/my/long/path.txt".to_string(),
            "node_modules".to_string(),
        ];

        // .git should always be excluded
        assert!(!should_include_entry(
            Path::new("/base/.git"),
            input_dir,
            &excludes
        ));
        assert!(!should_include_entry(
            Path::new("/base/src/.git"),
            input_dir,
            &excludes
        ));

        // Absolute-style excludes
        assert!(!should_include_entry(
            Path::new("/base/target"),
            input_dir,
            &excludes
        ));
        assert!(!should_include_entry(
            Path::new("/base/target/file.txt"),
            input_dir,
            &excludes
        ));
        assert!(!should_include_entry(
            Path::new("/base/target/my/long/path.txt"),
            input_dir,
            &excludes
        ));
        assert!(should_include_entry(
            Path::new("/base/src/target"),
            input_dir,
            &excludes
        ));

        // Relative-style excludes
        assert!(!should_include_entry(
            Path::new("/base/node_modules"),
            input_dir,
            &excludes
        ));
        assert!(!should_include_entry(
            Path::new("/base/src/node_modules"),
            input_dir,
            &excludes
        ));

        // Normal files
        assert!(should_include_entry(
            Path::new("/base/src/main.rs"),
            input_dir,
            &excludes
        ));
    }

    #[test]
    fn test_apply_line_removals() {
        let content = "line1\nline2\n#[test]\nfn test() {\n}\nline6";
        let lines_to_remove = vec![(4, 5)];
        let result = apply_line_removals(content, &lines_to_remove);
        assert_eq!(result, "line1\nline2\nline6");
    }

    #[test]
    fn test_expr_contains_test() {
        let expr: syn::Expr = syn::parse_str("test").unwrap();
        assert!(expr_contains_test(&expr));

        let expr: syn::Expr = syn::parse_str("(test)").unwrap();
        assert!(expr_contains_test(&expr));

        let expr: syn::Expr = syn::parse_str("all(unix, test)").unwrap();
        assert!(expr_contains_test(&expr));

        let expr: syn::Expr = syn::parse_str("any(windows, test)").unwrap();
        assert!(expr_contains_test(&expr));

        let expr: syn::Expr = syn::parse_str("not(test)").unwrap();
        assert!(expr_contains_test(&expr));

        let expr: syn::Expr = syn::parse_str("debug_assertions").unwrap();
        assert!(!expr_contains_test(&expr));
    }

    #[test]
    fn test_has_cfg_test() {
        let attr: syn::Attribute = syn::parse_quote!(#[test]);
        assert!(has_cfg_test(&[attr]));

        let attr: syn::Attribute = syn::parse_quote!(#[cfg(test)]);
        assert!(has_cfg_test(&[attr]));

        let attr: syn::Attribute = syn::parse_quote!(#[cfg(all(feature = "foo", test))]);
        assert!(has_cfg_test(&[attr]));

        let attr: syn::Attribute = syn::parse_quote!(#[cfg_attr(feature = "bar", test)]);
        assert!(has_cfg_test(&[attr]));

        let attr: syn::Attribute = syn::parse_quote!(#[derive(Debug)]);
        assert!(!has_cfg_test(&[attr]));
    }

    #[test]
    fn test_strip_cfg_attr() {
        let input = r#"#[cfg_attr(feature = "magic", test)]
fn magic_test() {}

fn prod() {}
"#;
        let output = strip_test_file(input).unwrap();
        assert_eq!(output, "fn prod() {}\n");
    }

    #[test]
    fn test_get_item_attrs() {
        let item: syn::Item = syn::parse_quote!(
            #[must_use]
            fn foo() {}
        );
        let attrs = get_item_attrs(&item).unwrap();
        assert_eq!(attrs.len(), 1);
        assert!(attrs[0].path().is_ident("must_use"));

        let item: syn::Item = syn::parse_quote!(
            #[derive(Debug)]
            struct Bar;
        );
        let attrs = get_item_attrs(&item).unwrap();
        assert_eq!(attrs.len(), 1);
        assert!(attrs[0].path().is_ident("derive"));
    }

    #[test]
    fn test_orchestration_strips_and_writes_through_trait() {
        let temp = tempfile::tempdir().unwrap();
        let input_dir = temp.path().join("input");
        fs::create_dir_all(input_dir.join("src")).unwrap();
        fs::write(
            input_dir.join("lib.rs"),
            "fn prod() {}\n#[test]\nfn t() {}\n",
        )
        .unwrap();
        fs::write(input_dir.join("notes.txt"), "some notes").unwrap();
        fs::write(
            input_dir.join("src").join("main.rs"),
            "fn main() {}\n#[cfg(test)]\nmod tests {}\n",
        )
        .unwrap();

        let mut mock = MockTreeWriter::new();
        mock.expect_create_directory()
            .withf(|path| path == Path::new(""))
            .times(1)
            .returning(|_| Ok(()));
        mock.expect_create_directory()
            .withf(|path| path == Path::new("src"))
            .times(1)
            .returning(|_| Ok(()));
        mock.expect_write_file()
            .withf(|path, content| {
                path == Path::new("lib.rs") && content == b"fn prod() {}\n".as_slice()
            })
            .times(1)
            .returning(|_, _| Ok(()));
        mock.expect_write_file()
            .withf(|path, content| {
                path == Path::new("src/main.rs") && content == b"fn main() {}\n".as_slice()
            })
            .times(1)
            .returning(|_, _| Ok(()));
        mock.expect_copy_file()
            .withf(|path| path == Path::new("notes.txt"))
            .times(1)
            .returning(|_| Ok(()));

        strip_tree(&input_dir, &mut mock, &[]).unwrap();
    }

    #[test]
    fn test_orchestration_never_visits_excluded_entries() {
        let temp = tempfile::tempdir().unwrap();
        let input_dir = temp.path().join("input");
        fs::create_dir_all(input_dir.join(".git")).unwrap();
        fs::write(input_dir.join(".git").join("config"), "git config").unwrap();
        fs::write(input_dir.join("ignored.txt"), "ignored").unwrap();
        fs::write(input_dir.join("keep.txt"), "kept").unwrap();

        let mut mock = MockTreeWriter::new();
        mock.expect_create_directory()
            .withf(|path| path == Path::new(""))
            .times(1)
            .returning(|_| Ok(()));
        mock.expect_copy_file()
            .withf(|path| path == Path::new("keep.txt"))
            .times(1)
            .returning(|_| Ok(()));

        strip_tree(
            &input_dir,
            &mut mock,
            &["ignored.txt".to_string()],
        )
        .unwrap();
    }

    #[test]
    fn test_copy_writer_writes_to_output_tree() {
        let temp = tempfile::tempdir().unwrap();
        let input_dir = temp.path().join("input");
        let output_dir = temp.path().join("output");
        fs::create_dir_all(input_dir.join("src")).unwrap();
        let rust_content = "fn prod() {}\n#[test]\nfn t() {}\n";
        fs::write(input_dir.join("src").join("lib.rs"), rust_content).unwrap();
        fs::write(input_dir.join("notes.txt"), "some notes").unwrap();

        let mut writer = CopyWriter {
            input_root: input_dir.clone(),
            output_root: output_dir.clone(),
        };
        strip_tree(&input_dir, &mut writer, &[]).unwrap();

        assert!(output_dir.join("src").is_dir());
        assert_eq!(
            fs::read_to_string(output_dir.join("src").join("lib.rs")).unwrap(),
            "fn prod() {}\n"
        );
        assert_eq!(
            fs::read_to_string(output_dir.join("notes.txt")).unwrap(),
            "some notes"
        );
    }

    #[test]
    fn test_in_place_writer_strips_only_included_files() {
        let temp = tempfile::tempdir().unwrap();
        let input_dir = temp.path().join("input");
        fs::create_dir_all(input_dir.join("src")).unwrap();
        let rust_content = "fn prod() {}\n#[test]\nfn t() {}\n";
        let excluded_content = "fn prod() {}\n#[test]\nfn t() {}\n";
        fs::write(input_dir.join("src").join("lib.rs"), rust_content).unwrap();
        fs::write(input_dir.join("excluded.rs"), excluded_content).unwrap();
        fs::write(input_dir.join("notes.txt"), "some notes").unwrap();

        let mut writer = InPlaceWriter {
            root: input_dir.clone(),
        };
        strip_tree(&input_dir, &mut writer, &["/excluded.rs".to_string()]).unwrap();

        assert_eq!(
            fs::read_to_string(input_dir.join("src").join("lib.rs")).unwrap(),
            "fn prod() {}\n"
        );
        assert_eq!(
            fs::read_to_string(input_dir.join("excluded.rs")).unwrap(),
            excluded_content
        );
        assert_eq!(
            fs::read_to_string(input_dir.join("notes.txt")).unwrap(),
            "some notes"
        );
    }
}
