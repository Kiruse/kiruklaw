#[derive(Clone)]
struct S;

#[kiruklaw_macros::toolset]
impl AgentToolset<()> for S {
  /// Does something.
  #[tool(foo)]
  async fn bad(&self) -> Result<String, anyhow::Error> {
    Ok(String::new())
  }
}

fn main() {}
