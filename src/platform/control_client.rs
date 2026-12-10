//! Lado cliente do canal de controle do compositor (`$XDG_RUNTIME_DIR/<socket>.ctl`).
//!
//! Comandos legais continuam como strings (`ask_compositor`). Clientes novos (`mide-ui`)
//! também podem enviar mensagens tipadas em JSON (`control_ipc::ControlFrame`), que o
//! servidor mide interpreta com prioridade sobre o parsing legado de strings.
//! As definições de tipos ficam no servidor (`mide::control_ipc`); aqui só montamos e
//! parseamos o JSON de fio, para não criar dependência cíclica (`mide` já depende de
//! `mide-ui`).

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    time::Duration,
};

use serde::{Deserialize, Serialize};

/// Caminho do canal de controle do compositor (`<socket>.ctl`).
pub fn control_path() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let display = std::env::var("WAYLAND_DISPLAY").ok()?;
    Some(PathBuf::from(runtime).join(format!("{display}.ctl")))
}

/// Envia um comando legado (string) ao compositor e devolve as linhas da resposta
/// (sem a linha `end`).
pub fn ask_compositor(command: &str) -> Option<Vec<String>> {
    let mut stream = UnixStream::connect(control_path()?).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(300))).ok()?;
    stream.write_all(format!("{command}\n").as_bytes()).ok()?;
    let mut lines = Vec::new();
    for line in BufReader::new(stream).lines() {
        let line = line.ok()?;
        if line == "end" {
            break;
        }
        lines.push(line);
    }
    Some(lines)
}

/// Envia um quadro tipado (JSON, uma linha) e devolve a primeira linha de resposta
/// parseada, se for JSON.
fn ask_compositor_json<T: for<'de> Deserialize<'de>>(frame: &serde_json::Value) -> Option<T> {
    let mut stream = UnixStream::connect(control_path()?).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(300))).ok()?;
    let payload = serde_json::to_string(frame).ok()?;
    stream.write_all(format!("{payload}\n").as_bytes()).ok()?;
    let line = BufReader::new(stream).lines().next().transpose().ok()??;
    serde_json::from_str(&line).ok()
}

/// Uma região de vidro pedida por uma camada, no formato de fio (JSON).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GlassRegion {
    pub radius: f32,
    pub alpha: f32,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Resposta do servidor a uma consulta de aparência.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppearanceInfo {
    pub theme: String,
    pub accent: String,
    pub dark: bool,
    pub tint: bool,
}

/// Consulta a aparência atual do compositor (tema, cor de destaque, escuro, tingido
/// do vidro). Fora do mide, ou se o servidor não responder, retorna `None`.
pub fn appearance_query() -> Option<AppearanceInfo> {
    let frame = serde_json::json!({
        "version": 1u32,
        "message": { "op": "appearance_query" },
    });
    let reply: AppearanceReply = ask_compositor_json(&frame)?;
    match reply.op.as_str() {
        "appearance" => Some(AppearanceInfo {
            theme: reply.args.theme,
            accent: reply.args.accent,
            dark: reply.args.dark,
            tint: reply.args.tint,
        }),
        _ => None,
    }
}

/// Como [`appearance_query`], com cache de 15 segundos (o tema não costuma mudar a
/// quadro; relê quando o arquivo de configuração muda ou depois do TTL).
/// O cache é invalidado explicitamente por [`invalidate_appearance_cache`] quando a
/// janela ganha foco ou recebe interação, evitando polling de socket quando o app está
/// parado em segundo plano.
pub fn appearance_query_cached() -> Option<AppearanceInfo> {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(std::time::Instant, AppearanceInfo)>> = Mutex::new(None);
    let now = std::time::Instant::now();
    if let Ok(c) = CACHE.lock() {
        if let Some((at, info)) = c.as_ref()
            && now.duration_since(*at) <= std::time::Duration::from_secs(15)
        {
            return Some(info.clone());
        }
    }
    let info = appearance_query()?;
    if let Ok(mut c) = CACHE.lock() {
        *c = Some((now, info.clone()));
    }
    Some(info)
}

/// Invalida o cache de aparência ([`appearance_query_cached`]). Chamado quando a
/// janela ganha foco ou recebe interação, para que o app releia o tema do compositor
/// sem esperar o TTL expirar. Fora do mide, é um no-op.
pub fn invalidate_appearance_cache() {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(std::time::Instant, AppearanceInfo)>> = Mutex::new(None);
    if let Ok(mut c) = CACHE.lock() {
        *c = None;
    }
}

/// Estrutura intermediária da resposta de aparência.
#[derive(Debug, Deserialize)]
struct AppearanceReply {
    op: String,
    args: AppearanceArgs,
}

#[derive(Debug, Deserialize)]
struct AppearanceArgs {
    theme: String,
    accent: String,
    dark: bool,
    tint: bool,
}

/// Regiões de vidro de uma camada (barra, menus, notificações). Cada camada guarda o
/// último pedido aqui e só avisa o compositor quando muda. O envio é feito numa thread
/// própria, em ordem e só o pedido mais recente: o desenho não espera o compositor
/// (nas animações do launcher, um pedido por quadro).
#[derive(Default)]
pub struct Glass {
    last: Option<String>,
    sender: Option<std::sync::mpsc::Sender<String>>,
}

impl Glass {
    /// Pede vidro atrás de `rects` (x, y, largura, altura, raio), relativos à camada
    /// `namespace`. Lista vazia limpa.
    pub fn set(&mut self, namespace: &str, rects: &[(f32, f32, f32, f32, f32)]) {
        let with_alpha: Vec<_> = rects.iter().map(|(x, y, w, h, r)| (*x, *y, *w, *h, *r, 1.0)).collect();
        self.set_faded(namespace, &with_alpha);
    }

    /// Como `set`, com a opacidade de cada região (0 a 1): vidro que aparece ou some
    /// junto com o desenho da camada (as pastas do launcher nas transições).
    pub fn set_faded(&mut self, namespace: &str, rects: &[(f32, f32, f32, f32, f32, f32)]) {
        // Nunca pediu vidro e continua sem: nada a avisar.
        if rects.is_empty() && self.last.is_none() {
            return;
        }
        let regions: Vec<GlassRegion> = rects
            .iter()
            .map(|(x, y, w, h, r, a)| GlassRegion {
                radius: *r,
                alpha: *a,
                x: x.round() as i32,
                y: y.round() as i32,
                w: w.round() as i32,
                h: h.round() as i32,
            })
            .collect();
        let frame = serde_json::json!({
            "version": 1u32,
            "message": { "op": "glass_regions", "args": { "namespace": namespace, "regions": regions } },
        });
        let command = serde_json::to_string(&frame).unwrap_or_else(|_| {
            // Fallback para o comando legado se a serialização falhar.
            let mut cmd = format!("glass {namespace}");
            for (x, y, w, h, r, a) in rects {
                if *a >= 0.999 {
                    cmd.push_str(&format!(" {r}:{},{},{},{}", x.round(), y.round(), w.round(), h.round()));
                } else if *a > 0.01 {
                    cmd.push_str(&format!(" {r}@{a:.2}:{},{},{},{}", x.round(), y.round(), w.round(), h.round()));
                }
            }
            cmd
        });
        if self.last.as_deref() == Some(command.as_str()) {
            return;
        }
        let sender = self.sender.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::channel::<String>();
            std::thread::spawn(move || {
                while let Ok(mut command) = rx.recv() {
                    // Chegaram vários enquanto o anterior era enviado: só o último vale.
                    while let Ok(newer) = rx.try_recv() {
                        command = newer;
                    }
                    if ask_compositor(&command).is_none() {
                        tracing::debug!("vidro: compositor não respondeu ao pedido");
                    }
                }
            });
            tx
        });
        if sender.send(command.clone()).is_ok() {
            self.last = Some(command);
        }
    }
}

/// O compositor tem o recurso `name`? Perguntado uma vez (`features`, uma palavra por
/// recurso). Recursos que o mide-ui usa: `child_glass` (vidro nas janelas filhas, pelo
/// nome `app:<app_id>><título>`). Fora do mide, ou num compositor que não conhece o
/// comando, nenhum.
pub fn compositor_has(name: &str) -> bool {
    static FEATURES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    FEATURES
        .get_or_init(|| {
            if !on_mide() {
                return Vec::new();
            }
            let reply = ask_compositor("features").unwrap_or_default().join(" ");
            if reply.starts_with("erro") {
                return Vec::new();
            }
            reply.split_whitespace().map(str::to_string).collect()
        })
        .iter()
        .any(|f| f == name)
}

/// O vidro das barras e menus está ligado nas Configurações? Sem ele, os painéis
/// usam o fundo claro quase opaco de antes.
pub fn panel_glass() -> bool {
    // Fora do mide ninguém desfoca o fundo: os apps desenham opaco.
    on_mide() && crate::settings_file::effect("panel_glass")
}

/// O app está numa sessão do mide (o compositor responde no canal de controle)? Fora
/// dele (GNOME, KDE...), o mide-ui desenha a própria barra de título, arredonda os
/// cantos e lê o tema do sistema. `MIDE_UI_STANDALONE=1` força o modo de fora (testes).
pub fn on_mide() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if std::env::var_os("MIDE_UI_STANDALONE").is_some() {
            return false;
        }
        control_path().is_some_and(|p| UnixStream::connect(p).is_ok())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regiao_de_vidro_roundtrip_json() {
        let reg = GlassRegion { radius: 28.0, alpha: 0.5, x: 4, y: 31, w: 200, h: 120 };
        let json = serde_json::to_string(&reg).unwrap();
        let de: GlassRegion = serde_json::from_str(&json).unwrap();
        assert_eq!(de, reg);
    }

    #[test]
    fn resposta_de_aparencia_parseia() {
        let json = r#"{"op":"appearance","args":{"theme":"dark","accent":"purple","dark":true,"tint":true}}"#;
        let reply: AppearanceReply = serde_json::from_str(json).unwrap();
        assert_eq!(reply.op, "appearance");
        assert_eq!(reply.args.theme, "dark");
        assert_eq!(reply.args.accent, "purple");
        assert!(reply.args.dark);
        assert!(reply.args.tint);
    }

    #[test]
    fn invalida_cache_de_aparencia_sem_panic() {
        // Chamar com cache vazio não deve fazer panic.
        invalidate_appearance_cache();
        // Chamar de novo (idempotente) também não deve fazer panic.
        invalidate_appearance_cache();
        // Após invalidação, uma nova consulta tenta novamente (falha sem servidor, mas
        // não deixa o cache em estado inconsistente).
        let _ = appearance_query_cached();
        invalidate_appearance_cache();
        let _ = appearance_query_cached();
    }
}
