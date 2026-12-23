//! The shaders parse and validate, with naga's own error messages (through wgpu a
//! broken shader only reports "parsing error").

fn check(name: &str, source: &str) {
    let module = match naga::front::wgsl::parse_str(source) {
        Ok(m) => m,
        Err(e) => panic!("{name}:\n{}", e.emit_to_string(source)),
    };
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    );
    if let Err(e) = validator.validate(&module) {
        panic!("{name}:\n{}", e.emit_to_string(source));
    }
}

#[test]
fn shaders_are_valid() {
    check("develop.wgsl", include_str!("../src/develop.wgsl"));
    check("detail.wgsl", include_str!("../src/detail.wgsl"));
}
