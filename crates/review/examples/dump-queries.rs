//! Prints a GraphQL document the GitHub client sends, by name, or every name; the contract
//! recorder (`contract/record.sh`) records responses to exactly these strings.

fn main() {
    let name = std::env::args().nth(1);
    match name {
        None => {
            for (n, _) in bruh_review::GRAPHQL_DOCUMENTS {
                println!("{n}");
            }
        }
        Some(name) => match bruh_review::GRAPHQL_DOCUMENTS
            .iter()
            .find(|(n, _)| *n == name)
        {
            Some((_, q)) => print!("{q}"),
            None => {
                eprintln!("no GraphQL document {name}");
                std::process::exit(2);
            }
        },
    }
}
