//! Writes an encrypted backup with made-up contents: `test_backup <folder> <password>`.

use orchard_core::contents::fixture::write;
use orchard_core::personal::fixture::files;

fn main() {
    let mut arguments = std::env::args().skip(1);
    let folder = arguments.next().expect("a folder");
    let password = arguments.next().expect("a password");
    write(folder.as_ref(), &files(), Some(&password));
}
