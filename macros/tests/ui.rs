#[test]
fn ui() {
  let t = trybuild::TestCases::new();
  t.compile_fail("tests/ui/self_receiver.rs");
  t.compile_fail("tests/ui/readonly_mut_self.rs");
  t.compile_fail("tests/ui/unsupported_type.rs");
  t.compile_fail("tests/ui/strip_mismatch.rs");
  t.compile_fail("tests/ui/tool_attr_unknown_flag.rs");
  t.compile_fail("tests/ui/tool_arg_hidden.rs");
}
