#[derive(Clone)]
struct S;

#[kiruklaw_macros::toolset]
impl AgentToolset<()> for S {
  /// Does something.
  async fn bad(&self, #[tool(hidden)] x: u32) -> Result<String, anyhow::Error> {
    Ok(String::new())
  }
}

fn main() {}
