use joyshockmapper_gyro_engine::{GyroEngine, GyroFrame, GyroSettings};
use std::{env, fs};

fn main() {
    let path = env::args().nth(1).expect("usage: gyro-parity <frames.csv>");
    let source = fs::read_to_string(path).expect("read frames");
    let settings = GyroSettings {
        sensitivity_low: [0.5, 0.75],
        sensitivity_high: [2.0, 1.5],
        threshold_low: 10.0,
        threshold_high: 100.0,
        cutoff_speed: 1.0,
        cutoff_recovery: 3.0,
        ..GyroSettings::default()
    };
    let mut engine = GyroEngine::default();
    println!("frame,velocity_x,velocity_y,delta_x,delta_y,pixel_x,pixel_y");
    for (index, line) in source
        .lines()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .enumerate()
    {
        let values = line.split(',').collect::<Vec<_>>();
        let frame = GyroFrame {
            dt_seconds: values[0].parse().unwrap(),
            hold_pressed: values[1] == "1",
            gyro_x: values[2].parse().unwrap(),
            gyro_y: values[3].parse().unwrap(),
            gyro_z: values[4].parse().unwrap(),
        };
        let output = engine.process(frame, settings);
        println!(
            "{index},{:.9},{:.9},{:.9},{:.9},{},{}",
            output.velocity[0],
            output.velocity[1],
            output.mouse_delta[0],
            output.mouse_delta[1],
            output.mouse_pixels[0],
            output.mouse_pixels[1]
        );
    }
}
