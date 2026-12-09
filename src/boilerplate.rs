#[derive(Debug, Clone)]
pub struct BoilerplateSpec { pub language: String, pub name: String, pub description: String }

pub fn languages() -> Vec<String> { ["Rust","Python","C","C++","Java","C#","JavaScript","TypeScript","HTML","Pascal"].into_iter().map(str::to_owned).collect() }

pub fn generate(spec: &BoilerplateSpec) -> String {
    let name = if spec.name.trim().is_empty() { "app" } else { spec.name.trim() };
    let description = spec.description.trim();
    match spec.language.as_str() {
        "Rust" => format!("//! {description}\n\nfn main() {{\n    println!(\"{name}\");\n}}\n"),
        "Python" => format!("\"\"\"{description}\"\"\"\n\ndef main() -> None:\n    print(\"{name}\")\n\nif __name__ == \"__main__\":\n    main()\n"),
        "C" => format!("/* {description} */\n#include <stdio.h>\n\nint main(void) {{\n    puts(\"{name}\");\n    return 0;\n}}\n"),
        "C++" => format!("// {description}\n#include <iostream>\n\nint main() {{\n    std::cout << \"{name}\\n\";\n    return 0;\n}}\n"),
        "Java" => format!("// {description}\npublic final class Main {{\n    public static void main(String[] args) {{\n        System.out.println(\"{name}\");\n    }}\n}}\n"),
        "C#" => format!("// {description}\nusing System;\n\ninternal static class Program\n{{\n    private static void Main() => Console.WriteLine(\"{name}\");\n}}\n"),
        "JavaScript" => format!("// {description}\nfunction main() {{\n  console.log(\"{name}\");\n}}\n\nmain();\n"),
        "TypeScript" => format!("// {description}\nfunction main(): void {{\n  console.log(\"{name}\");\n}}\n\nmain();\n"),
        "HTML" => format!("<!doctype html>\n<html lang=\"en\">\n<head>\n  <meta charset=\"utf-8\">\n  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n  <title>{name}</title>\n</head>\n<body>\n  <main>\n    <h1>{name}</h1>\n    <p>{description}</p>\n  </main>\n</body>\n</html>\n"),
        "Pascal" => format!("program {name};\n\n{{ {description} }}\nbegin\n  WriteLn('{name}');\nend.\n"),
        _ => format!("{description}\n"),
    }
}

#[cfg(test)] mod tests { use super::*; #[test] fn rust_template_is_real_program(){ assert!(generate(&BoilerplateSpec{language:"Rust".into(),name:"demo".into(),description:"x".into()}).contains("fn main()")); } }
