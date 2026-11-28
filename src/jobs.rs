//! Trabajos en segundo plano: la interfaz nunca se bloquea mientras se formatea, se
//! comprueba un disco o se espera a que el usuario escriba su contraseña.

use nucleo::helper::Helper;
use nucleo::i18n;
use nucleo::model::Disk;
use nucleo::ops::{self, Event, Op};
use nucleo::runner::Runner;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use nucleo::{t, tr};
use std::time::{Duration, Instant};

/// Proceso auxiliar con privilegios, compartido por todos los trabajos. Se lanza la
/// primera vez que hace falta (el sistema pide la contraseña una sola vez por sesión).
pub type SharedHelper = Arc<Mutex<Option<Helper>>>;

pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Hay un auxiliar ya autorizado. Sirve para pintar el candado sin hablar con él.
static AUTHORIZED: AtomicBool = AtomicBool::new(false);
/// Hay una comprobación del auxiliar en marcha en segundo plano.
static CHECKING: AtomicBool = AtomicBool::new(false);
/// Momento de la última comprobación del auxiliar.
static LAST_CHECK: Mutex<Option<Instant>> = Mutex::new(None);
/// Cada cuánto se comprueba, fuera del hilo de dibujo, que el auxiliar sigue ahí.
const CHECK_EVERY: Duration = Duration::from_secs(5);

/// Ejecuta `f` con el auxiliar, arrancándolo si no está en marcha.
pub fn with_helper<T>(shared: &SharedHelper, f: impl FnOnce(&mut dyn Runner) -> Result<T, String>) -> Result<T, String> {
    let mut guard = lock(shared);
    let alive = guard.as_mut().is_some_and(|h| h.alive());
    if !alive {
        // Antes de arrancarlo: puede fallar o tardar minutos esperando la contraseña,
        // y mientras tanto el candado no debe aparecer abierto.
        AUTHORIZED.store(false, Ordering::Relaxed);
        *guard = None;
        let exe = std::env::current_exe().map_err(|e| tr!("No se pudo localizar el programa: {error}", error = e))?;
        // Arranca ya con el idioma actual: lo recibe como argumento.
        *guard = Some(Helper::start(&exe)?);
    }
    AUTHORIZED.store(true, Ordering::Relaxed);
    *lock(&LAST_CHECK) = Some(Instant::now());
    match guard.as_mut() {
        Some(h) => {
            // Si el usuario ha cambiado de idioma desde que se arrancó, se le avisa
            // antes de encargarle nada, para que sus mensajes salgan en el nuevo.
            if h.lang() != i18n::lang() {
                h.set_lang(i18n::lang());
            }
            f(h)
        }
        None => Err(t("No se pudo iniciar el proceso auxiliar.").into()),
    }
}

/// ¿Está ya autorizado el auxiliar? (para el candado de la barra lateral)
///
/// Se llama en cada fotograma, así que no espera a nada: devuelve lo último que se
/// sabe y, de vez en cuando, lanza en segundo plano la comprobación de que el auxiliar
/// sigue respondiendo.
pub fn unlocked(shared: &SharedHelper, ctx: &egui::Context) -> bool {
    let authorized = AUTHORIZED.load(Ordering::Relaxed);
    if !authorized {
        return false;
    }
    let due = lock(&LAST_CHECK).is_none_or(|at| at.elapsed() >= CHECK_EVERY);
    if due && !CHECKING.swap(true, Ordering::Relaxed) {
        *lock(&LAST_CHECK) = Some(Instant::now());
        let (shared, ctx) = (shared.clone(), ctx.clone());
        std::thread::spawn(move || {
            // Si está ocupado, un trabajo lo está usando: no hay nada que comprobar.
            let guard = match shared.try_lock() {
                Ok(g) => Some(g),
                Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => None,
            };
            // El resultado se anota sin soltar el auxiliar, para no pisar a un trabajo
            // que lo vuelva a arrancar justo después.
            if let Some(mut g) = guard {
                if !g.as_mut().is_some_and(|h| h.alive()) {
                    AUTHORIZED.store(false, Ordering::Relaxed);
                    ctx.request_repaint();
                }
            }
            CHECKING.store(false, Ordering::Relaxed);
        });
    }
    authorized
}

#[derive(Default)]
pub struct JobState {
    pub step: String,
    pub log: Vec<String>,
    pub result: Option<Result<String, String>>,
}

pub struct Job {
    pub title: String,
    pub state: Arc<Mutex<JobState>>,
    pub started: Instant,
    /// Al terminar hay que volver a leer los discos.
    pub rescan: bool,
    /// Si termina bien y no hay nada que contar, la hoja se cierra sola.
    pub quiet: bool,
    pub show_log: bool,
}

fn push_event(state: &Arc<Mutex<JobState>>, ev: Event) {
    let mut st = lock(state);
    match ev {
        Event::Step(s) => {
            st.step = s.to_string();
            st.log.push(format!("▸ {s}"));
        }
        Event::Line(l) => {
            let l = l.trim_end();
            if !l.is_empty() {
                st.log.push(format!("   {l}"));
            }
        }
    }
    let n = st.log.len();
    if n > 2000 {
        st.log.drain(..n - 2000);
    }
}

/// Lanza un trabajo que necesita privilegios.
pub fn privileged(title: impl Into<String>, helper: &SharedHelper, ctx: &egui::Context, f: impl FnOnce(&mut dyn Runner, &mut dyn FnMut(Event)) -> Result<String, String> + Send + 'static) -> Job {
    let state = Arc::new(Mutex::new(JobState { step: t("Esperando autorización…").into(), ..Default::default() }));
    let (st, helper, ctx) = (state.clone(), helper.clone(), ctx.clone());
    std::thread::spawn(move || {
        let st2 = st.clone();
        let ctx2 = ctx.clone();
        let res = with_helper(&helper, |runner| {
            lock(&st2).step = t("Preparando…").into();
            let mut on_event = |ev: Event| {
                push_event(&st2, ev);
                ctx2.request_repaint();
            };
            f(runner, &mut on_event)
        });
        lock(&st).result = Some(res);
        ctx.request_repaint();
    });
    Job { title: title.into(), state, started: Instant::now(), rescan: true, quiet: false, show_log: false }
}

/// Lanza un trabajo que no necesita privilegios (montar, expulsar, conectar una imagen…).
pub fn plain(title: impl Into<String>, ctx: &egui::Context, f: impl FnOnce() -> Result<String, String> + Send + 'static) -> Job {
    let title = title.into();
    let state = Arc::new(Mutex::new(JobState { step: title.clone(), ..Default::default() }));
    let (st, ctx) = (state.clone(), ctx.clone());
    std::thread::spawn(move || {
        let res = f();
        lock(&st).result = Some(res);
        ctx.request_repaint();
    });
    Job { title, state, started: Instant::now(), rescan: true, quiet: true, show_log: false }
}

/// Ejecuta una operación de disco.
pub fn operation(helper: &SharedHelper, ctx: &egui::Context, disk: Disk, op: Op) -> Job {
    let title = op.title(&disk);
    privileged(title, helper, ctx, move |runner, on_event| ops::execute(runner, &disk, &op, on_event))
}
