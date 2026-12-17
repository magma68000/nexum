mod config;
use config::Config;

fn main() {
    let c = Config::default();
    println!("{}", c.name);
}
