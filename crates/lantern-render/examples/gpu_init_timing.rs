//! Measure where GPU start-up time goes (instance, adapter, device).
use lantern_render::egui_wgpu::wgpu;
use std::time::Instant;

fn main() {
    let t = Instant::now();
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    if std::env::var_os("WGPU_BACKEND").is_none() {
        desc.backends = wgpu::Backends::DX12;
    }
    let instance = wgpu::Instance::new(desc);
    println!("instance   {:>7.1} ms", ms(t));
    if std::env::var_os("ENUM").is_some() {
        let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::DX12));
        println!("enumerate  {:>7.1} ms ({} adapters)", ms(t), adapters.len());
        for a in &adapters { println!("   {:?}", a.get_info().name); }
    }
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { power_preference: wgpu::PowerPreference::HighPerformance, ..Default::default() })).unwrap();
    println!("adapter    {:>7.1} ms  {:?}", ms(t), adapter.get_info().name);
    let (_d, _q) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
    println!("device     {:>7.1} ms", ms(t));
}
