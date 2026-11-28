//! DiskNova: utilidad de discos de cristal para Linux.

mod app;
mod files_view;
mod icons;
mod image_sheet;
mod jobs;
mod overview;
mod sectors;
mod settings;
mod sheets;
mod theme;
mod tool_sheets;
mod usage_view;
mod widgets;

pub const APP_NAME: &str = "DiskNova";
pub const APP_ID: &str = "es.rsalas.disknova";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();

    // Proceso auxiliar con privilegios: lo lanza la propia aplicación con pkexec.
    if args.get(1).map(String::as_str) == Some("--helper") {
        // El cuarto argumento es el idioma del usuario: el auxiliar arranca con el
        // entorno limpio y no puede averiguarlo por su cuenta.
        let code = match (args.get(2), args.get(3)) {
            (Some(socket), Some(token)) => nucleo::helper::serve_in(socket, token, args.get(4).map(String::as_str)),
            _ => 2,
        };
        std::process::exit(code);
    }
    // El idioma se fija antes de escribir o dibujar nada.
    nucleo::i18n::set_lang(settings::Settings::load().language());
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{APP_NAME} {APP_VERSION}");
        return Ok(());
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "{}",
            nucleo::tr!(
                "{name} {version} — utilidad de discos\n\nUso: disknova [opciones] [imagen]\n\n  imagen       Archivo de imagen de disco que se abre al arrancar\n  --demo       Muestra discos de demostración (no toca ningún disco real)\n  --version    Muestra la versión\n  --help       Muestra esta ayuda",
                name = APP_NAME,
                version = APP_VERSION
            )
        );
        return Ok(());
    }
    // Volcado del icono a PNG para el empaquetado: disknova --icono <tamaño> <archivo>
    if args.get(1).map(String::as_str) == Some("--icono") {
        let size: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(256);
        if let Some(path) = args.get(3) {
            let ok = image::save_buffer(path, &icons::app_icon(size), size, size, image::ColorType::Rgba8).is_ok();
            std::process::exit(if ok { 0 } else { 1 });
        }
        std::process::exit(2);
    }

    let demo = args.iter().any(|a| a == "--demo");
    let image = args.iter().skip(1).find(|a| !a.starts_with("--")).cloned();

    let viewport = egui::ViewportBuilder::default()
        .with_title(APP_NAME)
        .with_app_id(APP_ID)
        .with_inner_size([1180.0, 760.0])
        .with_min_inner_size([940.0, 600.0])
        .with_transparent(true)
        .with_decorations(false)
        .with_icon(egui::IconData { rgba: icons::app_icon(128), width: 128, height: 128 });
    // Sin sincronía vertical: con ella, en Wayland el dibujo se queda esperando al
    // compositor cuando la ventana no está a la vista (otro escritorio, minimizada) y la
    // aplicación deja de responder. El ritmo lo limita la propia aplicación.
    let options = eframe::NativeOptions { viewport, vsync: false, ..Default::default() };
    eframe::run_native(APP_NAME, options, Box::new(move |cc| Ok(Box::new(app::App::new(cc, demo, image)))))
}
