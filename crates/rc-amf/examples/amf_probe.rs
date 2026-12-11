//! Prints the AMF runtime version and everything the AV1 hardware encoder
//! of the installed driver reports about itself.
//!
//! ```text
//! cargo run -p rc-amf --release --example amf_probe
//! cargo run -p rc-amf --release --example amf_probe -- --properties
//! ```
#![expect(
    unsafe_code,
    reason = "the example creates its own Direct3D device through raw Win32 calls"
)]

#[expect(
    dead_code,
    reason = "shared with the amf_encode example, which uses the other half"
)]
mod support;

use std::error::Error;

use rc_amf::{AmfRuntime, AmfVersion, Av1Capabilities, IoCapabilities};

fn main() -> Result<(), Box<dyn Error>> {
    let list_properties = std::env::args().any(|arg| arg == "--properties");

    let runtime = AmfRuntime::load()?;
    println!("AMF runtime version : {}", runtime.version());
    println!("AMF header version  : {}", AmfVersion::HEADERS);

    let gpu = support::create_amd_device()?;
    println!(
        "Adapter             : {} (device id {:#06x}, {:.0} MiB dedicated)",
        gpu.name,
        gpu.device_id,
        support::mib(gpu.dedicated_memory as u64)
    );

    let protected_before = support::multithread_protected(&gpu.device)?;
    let caps = runtime.av1_capabilities(&gpu.device)?;
    let protected_after = support::multithread_protected(&gpu.device)?;
    println!(
        "ID3D11Multithread protection: {protected_before} before AMFContext::InitDX11, \
         {protected_after} after"
    );

    println!();
    println!("AV1 encoder capabilities (AMFVideoEncoderHW_AV1)");
    println!("  acceleration            : {:?}", caps.acceleration);
    print_option("hardware instances", caps.hw_instances);
    print_option("B-frames", caps.b_frames);
    print_option("pre-analysis", caps.pre_analysis);
    print_option("max throughput (MB/s)", caps.max_throughput);
    print_option("requested throughput", caps.requested_throughput);
    let needed = Av1Capabilities::throughput_for(2560, 1440, 60);
    if let Some(max) = caps.max_throughput.and_then(|max| u64::try_from(max).ok()) {
        #[expect(
            clippy::cast_precision_loss,
            reason = "display only; throughput values are far below 2^52"
        )]
        let ratio = max as f64 / needed as f64;
        println!("  2560x1440@60 needs      : {needed} MB/s ({ratio:.2}x headroom by this figure)");
    }
    print_option("max bitrate (bit/s)", caps.max_bitrate);
    print_option("max profile", caps.max_profile);
    print_option("max level", caps.max_level);
    print_option("max temporal layers", caps.max_temporal_layers);
    print_option("max LTR frames", caps.max_ltr_frames);
    print_option("tile output", caps.tile_output);
    print_option("smart access video", caps.smart_access_video);
    print_option("width alignment", caps.width_alignment);
    print_option("height alignment", caps.height_alignment);
    print_option("colour conversion", caps.color_conversion);
    print_io("input", &caps.input);
    print_io("output", &caps.output);

    println!();
    println!("All capability properties as reported");
    for (name, value) in &caps.properties {
        println!("  {name:<40} = {value}");
    }

    if list_properties {
        println!();
        println!("Encoder properties declared by this driver (name = default [min..max])");
        for property in runtime.av1_property_descriptions(&gpu.device)? {
            print!(
                "  {:<40} = {} [{} .. {}] access={:#x}",
                property.name, property.default, property.min, property.max, property.access
            );
            if !property.enum_values.is_empty() {
                let labels: Vec<String> = property
                    .enum_values
                    .iter()
                    .map(|(value, label)| format!("{value}={label}"))
                    .collect();
                print!(" {{{}}}", labels.join(", "));
            }
            println!();
        }
    } else {
        println!();
        println!("Run with --properties to list every encoder property and its default.");
    }
    Ok(())
}

fn print_option<T: std::fmt::Debug>(label: &str, value: Option<T>) {
    match value {
        Some(value) => println!("  {label:<24}: {value:?}"),
        None => println!("  {label:<24}: (not reported)"),
    }
}

fn print_io(label: &str, io: &IoCapabilities) {
    println!(
        "  {label:<24}: {}x{} .. {}x{}, vertical alignment {}",
        io.min_width, io.min_height, io.max_width, io.max_height, io.vertical_alignment
    );
    println!(
        "    surface formats (AMF_SURFACE_FORMAT, native): {:?}",
        io.formats
    );
    println!(
        "    memory types (AMF_MEMORY_TYPE, native)      : {:?}",
        io.memory_types
    );
}
