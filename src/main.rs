#[cfg(not(windows))]
compile_error!("ondisk supports Windows only for now");

mod path;

fn main() {}
