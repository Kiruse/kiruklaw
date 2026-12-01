#[kiruklaw_macros::tool]
async fn bad(x: std::collections::HashMap<String, u32>) -> Result<String, anyhow::Error> {
  Ok(String::new())
}

fn main() {}
