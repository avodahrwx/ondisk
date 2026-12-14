#[cfg(not(windows))]
compile_error!("ondisk supports Windows only for now");

mod classify;
mod path;
mod source;

fn main() {}
