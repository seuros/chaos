macro_rules! skip_if_sandbox {
    ($($return_value:expr)?) => {{
        let sandbox = $crate::spawn::CHAOS_SANDBOX_ENV_VAR;
        if ::std::env::var(sandbox).as_deref() == Ok("seatbelt") {
            eprintln!("{sandbox} is set to 'seatbelt', skipping test.");
            return $($return_value)?;
        }
    }};
}

macro_rules! skip_if_no_network {
    () => {{
        if ::std::env::var($crate::spawn::CHAOS_SANDBOX_NETWORK_DISABLED_ENV_VAR).is_ok() {
            println!("Skipping test: network is disabled in a Chaos sandbox.");
            return;
        }
    }};
}
