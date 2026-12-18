// SPDX-License-Identifier: MIT
use kiruklaw_agent_loop::tools::{AgentToolset, AgentToolsetMut};
use kiruklaw_macros::toolset;
use serde_json::json;

#[derive(Debug, Clone, Default)]
struct MathTools {
  owner: String,
  precision: u8,
}

#[toolset]
impl AgentToolset<()> for MathTools {
  /// Adds two numbers together.
  /// @a First operand
  /// @b Second operand
  async fn add(&self, a: i64, b: i64) -> Result<String, anyhow::Error> {
    if self.precision == 0 {
      return Ok(format!("{} + {} = {}", a, b, a + b));
    }
    Ok(format!(
      "{:.prec$} + {:.prec$} = {:.prec$}",
      a as f64,
      b as f64,
      (a + b) as f64,
      prec = self.precision as usize
    ))
  }

  /// Greets a person.
  /// @excited Add excitement
  async fn greet(&self, excited: Option<bool>) -> Result<String, anyhow::Error> {
    match excited {
      Some(true) => Ok(format!("Hello, {}!!!", self.owner)),
      _ => Ok(format!("Hello, {}.", self.owner)),
    }
  }
}

#[derive(Debug, Clone, Default)]
struct Counter {
  count: u64,
}

#[toolset]
impl AgentToolsetMut for Counter {
  /// Increments the counter by the given amount.
  /// @amount Amount to add
  async fn increment(&mut self, amount: u64) -> Result<String, anyhow::Error> {
    self.count += amount;
    Ok(format!("count is now {}", self.count))
  }
}

#[derive(Clone, Default)]
struct ReadOnlyTools {
  prefix: String,
}

#[toolset]
impl AgentToolset<()> for ReadOnlyTools {
  /// Returns the prefix.
  async fn get_prefix(&self) -> Result<String, anyhow::Error> {
    Ok(self.prefix.clone())
  }
}

#[derive(Clone)]
struct AppCtx<'a> {
  owner: &'a str,
  user_id: u64,
}

#[derive(Clone)]
struct CtxTools;

#[toolset]
impl<'a> AgentToolset<AppCtx<'a>> for CtxTools {
  /// Returns the user id from context.
  async fn get_user_id(&self, ctx: AppCtx<'a>) -> Result<String, anyhow::Error> {
    Ok(format!("{}", ctx.user_id))
  }

  /// Returns a greeting.
  /// @name The name to greet
  async fn greet_user(&self, ctx: AppCtx<'a>, name: String) -> Result<String, anyhow::Error> {
    Ok(format!("user {} says hi {}", ctx.owner, name))
  }
}

#[tokio::test]
async fn name_and_descriptors() {
  let tools = MathTools::default();
  assert_eq!(tools.name(), "math_tools");
  let descs = tools.tools();
  assert_eq!(descs.len(), 2);
  let names: Vec<String> = descs.iter().map(|d| d.name.clone()).collect();
  assert!(names.contains(&"math_tools--add".to_string()));
  assert!(names.contains(&"math_tools--greet".to_string()));
}

#[tokio::test]
async fn descriptor_fields() {
  let tools = MathTools::default();
  let desc = tools
    .tools()
    .into_iter()
    .find(|d| d.name == "math_tools--add")
    .unwrap();
  assert_eq!(desc.description, "Adds two numbers together.");
  assert_eq!(desc.args.len(), 2);
  assert_eq!(desc.args[0].name, "a");
  assert_eq!(desc.args[0].description.as_deref(), Some("First operand"));
  assert!(desc.args[0].required);
  assert_eq!(desc.args[1].name, "b");
  assert!(desc.args[1].required);
}

#[tokio::test]
async fn handle_success() {
  let tools = MathTools::default();
  let result = tools    .handle((), "add", r#"{"a": 1, "b": 2}"#.to_string()).await;
  assert_eq!(result, "1 + 2 = 3");
}

#[tokio::test]
async fn handle_stateful() {
  let tools = MathTools {
    precision: 2,
    ..Default::default()
  };
  let result = tools.handle((), "add", r#"{"a": 1, "b": 2}"#.to_string()).await;
  assert_eq!(result, "1.00 + 2.00 = 3.00");
}

#[tokio::test]
async fn handle_parse_error() {
  let tools = MathTools::default();
  let result = tools
    .handle((), "math_tools--add", "invalid json".to_string())
    .await;
  assert!(result.starts_with("Error: "));
}

#[tokio::test]
async fn handle_unknown_tool() {
  let tools = MathTools::default();
  let result = tools
    .handle((), "nonexistent", r#"{}"#.to_string())
    .await;
  assert_eq!(result, "Error: unknown tool nonexistent");
}

#[tokio::test]
async fn optional_arg_descriptor() {
  let tools = MathTools::default();
  let desc = tools
    .tools()
    .into_iter()
    .find(|d| d.name == "math_tools--greet")
    .unwrap();
  assert_eq!(desc.args.len(), 1);
  assert!(!desc.args[0].required);
}

#[tokio::test]
async fn optional_arg_handle() {
  let tools = MathTools {
    owner: "world".to_string(),
    ..Default::default()
  };
  assert_eq!(
    tools.handle((), "greet", r#"{}"#.to_string()).await,
    "Hello, world."
  );
  assert_eq!(
    tools
      .handle((), "greet", r#"{"excited": true}"#.to_string())
      .await,
    "Hello, world!!!"
  );
}

#[tokio::test]
async fn no_args() {
  #[derive(Clone)]
  struct Pinger;
  #[toolset]
  impl Pinger {
    /// Returns pong.
    async fn ping(&self) -> Result<String, anyhow::Error> {
      Ok("pong".to_string())
    }
  }
  let p = Pinger;
  assert_eq!(p.name(), "pinger");
  assert_eq!(Pinger::ID, "pinger");
  let descs = p.tools();
  assert_eq!(descs.len(), 1);
  assert_eq!(descs[0].name, "pinger--ping");
  assert!(descs[0].args.is_empty());
  assert_eq!(p.handle((), "ping", r#"{}"#.to_string()).await, "pong");
}

#[tokio::test]
async fn casing_camel() {
  #[derive(Clone)]
  struct CamelTools;
  #[toolset(casing = "camel")]
  impl CamelTools {
    /// Multiplies two numbers.
    /// @first_operand First operand
    /// @second_operand Second operand
    async fn multiply(
      &self,
      first_operand: i64,
      second_operand: i64,
    ) -> Result<String, anyhow::Error> {
      Ok(format!("{}", first_operand * second_operand))
    }
  }
  let ct = CamelTools;
  let descs = ct.tools();
  assert_eq!(descs[0].name, "camelTools--multiply");
  assert_eq!(descs[0].args[0].name, "firstOperand");
  assert_eq!(descs[0].args[1].name, "secondOperand");
  assert_eq!(
    ct.handle(
      (),
      "multiply",
      r#"{"firstOperand": 3, "secondOperand": 4}"#.to_string()
    )
    .await,
    "12"
  );
}

#[tokio::test]
async fn namespace_acronym_struct() {
  #[derive(Clone)]
  struct HTTPTools;
  #[toolset]
  impl HTTPTools {
    /// Performs a GET request.
    async fn get(&self) -> Result<String, anyhow::Error> {
      Ok("ok".to_string())
    }
  }
  let t = HTTPTools;
  assert_eq!(t.name(), "http_tools");
  assert_eq!(t.tools()[0].name, "http_tools--get");
  assert_eq!(t.handle((), "get", r#"{}"#.to_string()).await, "ok");
}

#[tokio::test]
async fn namespace_consecutive_acronym_struct() {
  #[derive(Clone)]
  struct XMLHTTPRequestHandler;
  #[toolset]
  impl XMLHTTPRequestHandler {
    /// Sends a request.
    async fn send(&self) -> Result<String, anyhow::Error> {
      Ok("sent".to_string())
    }
  }
  let t = XMLHTTPRequestHandler;
  assert_eq!(t.name(), "xmlhttp_request_handler");
  assert_eq!(t.tools()[0].name, "xmlhttp_request_handler--send");
}

#[tokio::test]
async fn namespace_acronym_suffix_struct() {
  #[derive(Clone)]
  struct ApiV2IOHandler;
  #[toolset]
  impl ApiV2IOHandler {
    /// Reads data.
    async fn read(&self) -> Result<String, anyhow::Error> {
      Ok("data".to_string())
    }
  }
  let t = ApiV2IOHandler;
  assert_eq!(t.name(), "api_v2io_handler");
  assert_eq!(t.tools()[0].name, "api_v2io_handler--read");
}

#[tokio::test]
async fn mutable() {
  let mut c = Counter::default();
  assert_eq!(
    c.handle((), "increment", r#"{"amount": 3}"#.to_string()).await,
    "count is now 3"
  );
  assert_eq!(
    c.handle((), "increment", r#"{"amount": 7}"#.to_string()).await,
    "count is now 10"
  );
  assert_eq!(c.count, 10);
}

#[tokio::test]
async fn readonly_toolset() {
  let t = ReadOnlyTools {
    prefix: "hello".to_string(),
  };
  assert_eq!(t.name(), "read_only_tools");
  let descs = t.tools();
  assert_eq!(descs.len(), 1);
  assert_eq!(descs[0].name, "read_only_tools--get_prefix");
  assert_eq!(
    t.handle((), "get_prefix", r#"{}"#.to_string())
      .await,
    "hello"
  );
}

#[tokio::test]
async fn readonly_handle_ref() {
  let t = ReadOnlyTools {
    prefix: "world".to_string(),
  };
  let result = t
    .handle((), "get_prefix", r#"{}"#.to_string())
    .await;
  assert_eq!(result, "world");
}

#[tokio::test]
async fn toolset_enum_dispatch() {
  use kiruklaw_agent_loop::tools::Toolset;
  let mut ts: Toolset = MathTools {
    owner: "test".to_string(),
    ..Default::default()
  }.to_toolset();
  assert_eq!(ts.name(), "math_tools");
  assert_eq!(ts.tools().len(), 2);
  assert_eq!(
    ts.handle((), "greet", r#"{"excited": true}"#.to_string()).await,
    "Hello, test!!!"
  );

  let mut ts = Counter::default().to_toolset();
  assert_eq!(ts.name(), "counter");
  assert_eq!(
    ts.handle((), "increment", r#"{"amount": 4}"#.to_string()).await,
    "count is now 4"
  );
  assert_eq!(
    ts.handle((), "increment", r#"{"amount": 2}"#.to_string()).await,
    "count is now 6"
  );
}

#[tokio::test]
async fn ctx_toolset() {
  let t = CtxTools;
  assert_eq!(t.name(), "ctx_tools");
  assert_eq!(CtxTools::ID, "ctx_tools");
  let descs = t.tools();
  assert_eq!(descs.len(), 2);
  assert_eq!(descs[0].name, "ctx_tools--get_user_id");
  assert_eq!(descs[1].name, "ctx_tools--greet_user");

  let ctx = AppCtx { owner: "bob", user_id: 42 };
  assert_eq!(
    t.handle(ctx.clone(), "get_user_id", r#"{}"#.to_string()).await,
    "42"
  );
  assert_eq!(
    t.handle(ctx.clone(), "greet_user", r#"{ "name": "alice" }"#.to_string()).await,
    "user bob says hi alice"
  );
}

#[tokio::test]
async fn ctx_toolset_to_toolset() {
  let mut ts = CtxTools.to_toolset();
  let ctx = AppCtx { owner: "test", user_id: 99 };
  assert_eq!(ts.name(), "ctx_tools");
  assert_eq!(
    ts.handle(ctx, "get_user_id", r#"{}"#.to_string()).await,
    "99"
  );
}

#[tokio::test]
async fn strip_suffix_attribute() {
  #[derive(Clone, Default)]
  struct MemoryModule;
  #[toolset(strip_suffix = "module")]
  impl MemoryModule {
    /// Recalls a memory.
    async fn recall(&self) -> Result<String, anyhow::Error> {
      Ok("recalled".to_string())
    }
  }
  let t = MemoryModule;
  assert_eq!(t.name(), "memory");
  assert_eq!(MemoryModule::ID, "memory");
  assert_eq!(t.tools()[0].name, "memory--recall");
  assert_eq!(t.handle((), "recall", r#"{}"#.to_string()).await, "recalled");
}

#[tokio::test]
async fn strip_prefix_attribute() {
  #[derive(Clone, Default)]
  struct ToolsMemory;
  #[toolset(strip_prefix = "tools")]
  impl ToolsMemory {
    /// Lists memories.
    async fn list(&self) -> Result<String, anyhow::Error> {
      Ok("listed".to_string())
    }
  }
  let t = ToolsMemory;
  assert_eq!(t.name(), "memory");
  assert_eq!(ToolsMemory::ID, "memory");
  assert_eq!(t.tools()[0].name, "memory--list");
  assert_eq!(t.handle((), "list", r#"{}"#.to_string()).await, "listed");
}

#[tokio::test]
async fn hidden_tool_inherent_impl() {
  #[derive(Clone, Default)]
  struct HiddenTools;
  #[toolset]
  impl HiddenTools {
    /// Adds two numbers.
    async fn add(&self, a: i64, b: i64) -> Result<String, anyhow::Error> {
      Ok(format!("{}", a + b))
    }

    /// A secret tool.
    /// @code The secret code
    #[tool(hidden)]
    async fn secret(&self, code: u32) -> Result<String, anyhow::Error> {
      Ok(format!("secret {}", code))
    }
  }
  let t = HiddenTools;
  assert_eq!(t.name(), "hidden_tools");
  let descs = t.tools();
  assert_eq!(descs.len(), 1);
  assert_eq!(descs[0].name, "hidden_tools--add");
  assert_eq!(
    t.handle((), "add", r#"{"a": 1, "b": 2}"#.to_string()).await,
    "3"
  );
  assert_eq!(
    t.handle((), "secret", r#"{"code": 7}"#.to_string()).await,
    "secret 7"
  );
}

#[tokio::test]
async fn hidden_tool_trait_impl() {
  #[derive(Clone, Default)]
  struct HiddenMutTools;
  #[toolset]
  impl AgentToolsetMut for HiddenMutTools {
    /// Shows a value.
    async fn show(&self, v: String) -> Result<String, anyhow::Error> {
      Ok(v)
    }

    #[tool(hidden)]
    async fn reset(&mut self) -> Result<String, anyhow::Error> {
      Ok("reset".to_string())
    }
  }
  let mut t = HiddenMutTools;
  let descs = t.tools();
  assert_eq!(descs.len(), 1);
  assert_eq!(descs[0].name, "hidden_mut_tools--show");
  assert_eq!(
    t.handle((), "show", r#"{"v": "hello"}"#.to_string()).await,
    "hello"
  );
  assert_eq!(t.handle((), "reset", r#"{}"#.to_string()).await, "reset");
}

#[tokio::test]
async fn hidden_toolset_inherent_impl() {
  #[derive(Clone, Default)]
  struct LegacyTools;
  #[toolset(hidden)]
  impl LegacyTools {
    /// Adds two numbers.
    async fn add(&self, a: i64, b: i64) -> Result<String, anyhow::Error> {
      Ok(format!("{}", a + b))
    }

    /// Greets a person.
    async fn greet(&self, name: String) -> Result<String, anyhow::Error> {
      Ok(format!("hi {}", name))
    }
  }
  let t = LegacyTools;
  assert_eq!(t.name(), "legacy_tools");
  // hidden: no tools advertised
  assert!(t.tools().is_empty());
  // but still callable for backwards compatibility
  assert_eq!(
    t.handle((), "add", r#"{"a": 1, "b": 2}"#.to_string()).await,
    "3"
  );
  assert_eq!(
    t.handle((), "greet", r#"{"name": "x"}"#.to_string()).await,
    "hi x"
  );
  assert_eq!(
    t.handle((), "unknown", r#"{}"#.to_string()).await,
    "Error: unknown tool unknown"
  );
}

#[tokio::test]
async fn hidden_toolset_trait_impl() {
  #[derive(Clone, Default)]
  struct LegacyMutTools;
  #[toolset(hidden)]
  impl AgentToolsetMut for LegacyMutTools {
    /// Increments the counter.
    async fn increment(&mut self, amount: u64) -> Result<String, anyhow::Error> {
      Ok(format!("{}", amount))
    }
  }
  let mut t = LegacyMutTools;
  assert!(t.tools().is_empty());
  assert_eq!(
    t.handle((), "increment", r#"{"amount": 5}"#.to_string()).await,
    "5"
  );
}

#[tokio::test]
async fn hidden_toolset_combined_with_other_attrs() {
  #[derive(Clone, Default)]
  struct ToolsLegacyCombo;
  #[toolset(hidden, strip_prefix = "tools")]
  impl ToolsLegacyCombo {
    /// Lists items.
    async fn list(&self) -> Result<String, anyhow::Error> {
      Ok("listed".to_string())
    }
  }
  let t = ToolsLegacyCombo;
  assert_eq!(t.name(), "legacy_combo");
  assert_eq!(ToolsLegacyCombo::ID, "legacy_combo");
  assert!(t.tools().is_empty());
  assert_eq!(t.handle((), "list", r#"{}"#.to_string()).await, "listed");
}

#[tokio::test]
async fn tool_alias_method() {
  #[derive(Clone, Default)]
  struct AliasTools;
  #[toolset]
  impl AliasTools {
    /// Adds two numbers.
    #[tool(alias = "sum", alias = "total")]
    async fn add(&self, a: i64, b: i64) -> Result<String, anyhow::Error> {
      Ok(format!("{}", a + b))
    }
  }
  let t = AliasTools;
  // only the actual name is exposed to the model
  let descs = t.tools();
  assert_eq!(descs.len(), 1);
  assert_eq!(descs[0].name, "alias_tools--add");
  // aliases from old recorded tool calls remap to the current method
  assert_eq!(
    t.handle((), "add", r#"{"a": 1, "b": 2}"#.to_string()).await,
    "3"
  );
  assert_eq!(
    t.handle((), "sum", r#"{"a": 1, "b": 2}"#.to_string()).await,
    "3"
  );
  assert_eq!(
    t.handle((), "total", r#"{"a": 1, "b": 2}"#.to_string()).await,
    "3"
  );
  assert_eq!(
    t.handle((), "unknown", r#"{}"#.to_string()).await,
    "Error: unknown tool unknown"
  );
}

#[tokio::test]
async fn tool_alias_args() {
  #[derive(Clone, Default)]
  struct ArgAliasTools;
  #[toolset]
  impl ArgAliasTools {
    /// Greets someone.
    /// @name Who to greet
    async fn greet(&self, #[tool(alias = "person")] name: String) -> Result<String, anyhow::Error> {
      Ok(format!("hi {}", name))
    }
  }
  let t = ArgAliasTools;
  // only the actual arg name is exposed to the model
  let desc = &t.tools()[0];
  assert_eq!(desc.name, "arg_alias_tools--greet");
  assert_eq!(desc.args.len(), 1);
  assert_eq!(desc.args[0].name, "name");
  // current name still works
  assert_eq!(
    t.handle((), "greet", r#"{"name": "a"}"#.to_string()).await,
    "hi a"
  );
  // old recorded arg key remaps to the current one
  assert_eq!(
    t.handle((), "greet", r#"{"person": "b"}"#.to_string()).await,
    "hi b"
  );
  // current name wins when both are present
  assert_eq!(
    t.handle((), "greet", r#"{"person": "old", "name": "new"}"#.to_string())
      .await,
    "hi new"
  );
}

#[tokio::test]
async fn tool_alias_multiple_and_hidden_combined() {
  #[derive(Clone, Default)]
  struct MultiAliasTools;
  #[toolset]
  impl MultiAliasTools {
    /// Doubles a value.
    /// @value The value
    #[tool(hidden, alias = "double_v1", alias = "double_v2")]
    async fn double(&self, #[tool(alias = "n")] value: i64) -> Result<String, anyhow::Error> {
      Ok(format!("{}", value * 2))
    }
  }
  let t = MultiAliasTools;
  // hidden: not exposed at all
  assert!(t.tools().is_empty());
  // but still callable under its aliases
  assert_eq!(
    t.handle((), "double_v1", r#"{"n": 3}"#.to_string()).await,
    "6"
  );
  assert_eq!(
    t.handle((), "double_v2", r#"{"n": 4}"#.to_string()).await,
    "8"
  );
  assert_eq!(
    t.handle((), "double", r#"{"value": 5}"#.to_string()).await,
    "10"
  );
}

#[tokio::test]
async fn tool_alias_args_camel_casing() {
  #[derive(Clone, Default)]
  struct CamelAliasTools;
  #[toolset(casing = "camel")]
  impl CamelAliasTools {
    /// Scales a value.
    /// @scale_factor How much to scale
    async fn scale(
      &self,
      #[tool(alias = "factor")] scale_factor: i64,
      base: i64,
    ) -> Result<String, anyhow::Error> {
      Ok(format!("{}", base * scale_factor))
    }
  }
  let t = CamelAliasTools;
  let desc = &t.tools()[0];
  assert_eq!(desc.args[0].name, "scaleFactor");
  // current camelCase key
  assert_eq!(
    t.handle((), "scale", r#"{"scaleFactor": 2, "base": 3}"#.to_string())
      .await,
    "6"
  );
  // old key remaps to the camelCase name
  assert_eq!(
    t.handle((), "scale", r#"{"factor": 4, "base": 5}"#.to_string())
      .await,
    "20"
  );
}

#[tokio::test]
async fn strip_prefix_and_suffix_with_casing() {
  #[derive(Clone, Default)]
  struct ToolsMemoryModule;
  #[toolset(casing = "kebab", strip_prefix = "tools", strip_suffix = "module")]
  impl ToolsMemoryModule {
    /// Recalls a memory.
    async fn recall(&self) -> Result<String, anyhow::Error> {
      Ok("recalled".to_string())
    }
  }
  let t = ToolsMemoryModule;
  assert_eq!(t.name(), "memory");
  assert_eq!(ToolsMemoryModule::ID, "memory");
  assert_eq!(t.tools()[0].name, "memory--recall");
  assert_eq!(t.handle((), "recall", r#"{}"#.to_string()).await, "recalled");
}

#[tokio::test]
async fn vec_args() {
  #[derive(Clone, Default)]
  struct ListTools;
  #[toolset]
  impl ListTools {
    /// Sums values, optionally weighted.
    /// @values The values to sum
    /// @weights Optional weights
    async fn weighted_sum(
      &self,
      values: Vec<i64>,
      weights: Option<Vec<f64>>,
    ) -> Result<String, anyhow::Error> {
      let base: i64 = values.iter().sum();
      let total = match weights {
        Some(ws) => ws.iter().sum::<f64>() * base as f64,
        None => base as f64,
      };
      Ok(format!("{total}"))
    }
  }
  let t = ListTools;
  assert_eq!(t.name(), "list_tools");
  let desc = t.tools().into_iter().next().unwrap();
  assert_eq!(desc.name, "list_tools--weighted_sum");
  assert_eq!(desc.args.len(), 2);
  assert_eq!(desc.args[0].name, "values");
  assert!(desc.args[0].required);
  assert_eq!(desc.args[1].name, "weights");
  assert!(!desc.args[1].required);

  let schema = desc.to_schema();
  let props = &schema["function"]["parameters"]["properties"];
  assert_eq!(props["values"]["type"], "array");
  assert_eq!(props["values"]["items"]["type"], "integer");
  assert_eq!(props["weights"]["type"], json!(["null", "array"]));
  assert_eq!(props["weights"]["items"]["type"], "number");
  assert_eq!(schema["function"]["parameters"]["required"], json!(["values"]));

  assert_eq!(
    t.handle((), "weighted_sum", r#"{"values": [1, 2, 3]}"#.to_string()).await,
    "6"
  );
  assert_eq!(
    t
      .handle(
        (),
        "weighted_sum",
        r#"{"values": [1, 2], "weights": [2.0, 0.5]}"#.to_string()
      )
      .await,
    "7.5"
  );
  assert_eq!(
    t
      .handle(
        (),
        "weighted_sum",
        r#"{"values": [1], "weights": null}"#.to_string()
      )
      .await,
    "1"
  );
}

#[tokio::test]
async fn vec_of_optional_args() {
  #[derive(Clone, Default)]
  struct JoinTools;
  #[toolset]
  impl JoinTools {
    /// Joins strings, skipping nulls.
    /// @parts The parts to join
    async fn join_skipping_nulls(
      &self,
      parts: Vec<Option<String>>,
    ) -> Result<String, anyhow::Error> {
      Ok(parts
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("-"))
    }
  }
  let t = JoinTools;
  let desc = t.tools().into_iter().next().unwrap();
  let schema = desc.to_schema();
  let props = &schema["function"]["parameters"]["properties"];
  assert_eq!(props["parts"]["type"], "array");
  assert_eq!(props["parts"]["items"]["type"], json!(["null", "string"]));
  assert_eq!(
    t
      .handle(
        (),
        "join_skipping_nulls",
        r#"{"parts": ["a", null, "b"]}"#.to_string()
      )
      .await,
    "a-b"
  );
}
