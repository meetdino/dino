/// Included by every test program: run past scripts/test-home.sh (its binary started by hand), it
/// ends here, before any test, rather than run them on your own home folder.
#[used]
#[cfg_attr(target_vendor = "apple", unsafe(link_section = "__DATA,__mod_init_func"))]
#[cfg_attr(not(target_vendor = "apple"), unsafe(link_section = ".init_array"))]
static ONLY_IN_A_TEST_HOME: extern "C" fn() = {
    extern "C" fn check() {
        let home = std::env::var_os("DINO_TEST_HOME");
        if home.is_none() || home != std::env::var_os("HOME") {
            eprintln!("these tests would run in your own home folder: run them with cargo, whose runner (scripts/test-home.sh) gives them one");
            std::process::exit(1);
        }
    }
    check
};
