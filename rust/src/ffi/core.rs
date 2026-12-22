//! Struct opaca exposta ao Dart: um dispositivo aberto, com identidade e
//! banco já carregados.
//!
//! `LocalIdentity` e `Store` são campos privados — o codegen do
//! `flutter_rust_bridge` detecta que não são codificáveis e trata `Core`
//! como tipo opaco automaticamente: o Dart recebe um handle e chama métodos
//! nele, nunca lê os campos diretamente.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use zeroize::Zeroizing;

use crate::expiry::ExpiryWake;
use crate::ffi::error::FfiError;
use crate::ffi::transfer::UnconfirmedOffer;
use crate::ffi::transfer_handles::TransferHandle;
use crate::ffi::types::{ContactDto, SafetyNumberDto, SealedNoticeDto};
use crate::message_events::MessageEvents;
use crate::session_events::SessionEvents;
use crate::transfer_events::TransferEvents;
use viska_proto::crypto::identity::LocalIdentity;
use viska_proto::crypto::pairing;
use viska_proto::crypto::safety_number::SafetyNumber;
use viska_proto::session::Session;
use viska_proto::store::{keyring, Store};

const DB_FILE_NAME: &str = "viska.sqlite3";
const STAGING_DIR_NAME: &str = "staging";
const OUTGOING_DIR_NAME: &str = "outgoing";

pub struct Core {
    // `pub(super)`, não privado: `ffi::session` (mesmo módulo pai `ffi`)
    // implementa métodos novos sobre `Core` num arquivo separado e precisa
    // desses três campos. Continuam inacessíveis de fora de `ffi` — a regra
    // "nenhum segredo cruza para o Dart" não depende de os campos serem
    // privados ao arquivo, só de não serem `pub` ao ponto de o codegen do
    // `flutter_rust_bridge` tentar codificá-los (que ele não tenta, porque
    // nenhum dos três tipos é serializável pela ponte).
    pub(super) identity: RwLock<LocalIdentity>,
    /// `Arc` porque a thread de expiração (`expiry`) segura o `Store` sem
    /// segurar a `Core`.
    pub(super) store: Arc<Store>,
    /// Sessões de mensagens em memória, uma por contato — nunca persistidas:
    /// reabrir o app começa sem sessão nenhuma, exatamente como dois
    /// aparelhos que nunca trocaram um handshake (`ffi/session.rs`).
    ///
    /// `Mutex`, não `RefCell`: mesmo motivo de `Store::conn` — os métodos do
    /// FFI são despachados pelo `flutter_rust_bridge` em threads do próprio
    /// pool, potencialmente diferentes a cada chamada.
    pub(super) sessions: Mutex<HashMap<[u8; 16], Session>>,
    /// Transferências de arquivo em andamento, uma por `file_id`. Os handles
    /// vivem só em RAM e somem no bloqueio, com as chaves; `store::transfers`,
    /// o `.staging` e a cópia em `outgoing/` bastam para reconstruí-los em
    /// `Core::resume_transfers` (§7.5).
    pub(super) transfers: Mutex<HashMap<[u8; 16], TransferHandle>>,
    /// `file_id`s sem handle no mapa que alguém está reconstruindo ou
    /// terminando a partir do disco (`ffi/transfer_handles.rs`). Ordem de
    /// travas: `transfers` antes desta.
    pub(super) transfer_claims: Mutex<std::collections::HashSet<[u8; 16]>>,
    /// Destinatário dos eventos de estado de sessão e o último estado entregue
    /// por contato. Ordem de travas: `sessions` antes de `session_events`,
    /// sempre — quem publica lê a sessão e emite sob as duas, para que o
    /// último evento entregue seja sempre o estado mais recente.
    pub(super) session_events: Mutex<SessionEvents>,
    /// Suítes acordadas para upgrade em memória (§6.2, D24), nunca persistidas.
    pub(super) agreed_upgrades: Mutex<HashMap<[u8; 16], u8>>,
    /// Ofertas de arquivo recebidas com tamanho acima do limite de auto-aceite,
    /// aguardando confirmação do usuário (Issue #23, U-08).
    pub(super) unconfirmed_offers: Mutex<HashMap<[u8; 16], UnconfirmedOffer>>,
    /// Destinatário dos eventos de transferência. Ordem de travas:
    /// `unconfirmed_offers` antes de `transfer_events`, sempre — a oferta muda e
    /// o evento sai sob a mesma trava, para o replay da assinatura não perder
    /// nem duplicar uma mudança concorrente.
    pub(super) transfer_events: Mutex<TransferEvents>,
    /// Quando cada lápide pediu um aviso ao Dart pela última vez
    /// (`ffi/transfer_notices.rs`): um envio retomado manda centenas de símbolos
    /// por segundo, e cada um não pode virar um aviso cifrado.
    pub(super) notice_requests: Mutex<HashMap<[u8; 16], std::time::Instant>>,
    /// Destinatário dos eventos de mensagem. `Arc` porque o observador do
    /// `Store` o segura. Nunca é tomado com a conexão do banco em mãos.
    pub(super) message_events: Arc<Mutex<MessageEvents>>,
    /// Acorda a thread de expiração, que sobe na primeira assinatura de
    /// eventos de mensagem e acaba junto com a `Core`. A `Core` do cofre-isca
    /// nunca assina, então nunca varre.
    pub(super) expiry_wake: Arc<ExpiryWake>,
    /// A thread de expiração já foi criada.
    pub(super) expiry_started: std::sync::atomic::AtomicBool,
    /// `<app_dir>/staging` — onde `.staging` de arquivos em recebimento
    /// ficam (§7.5). Não é segredo, só um caminho de diretório.
    pub(super) staging_dir: PathBuf,
    /// `<app_dir>/outgoing` — cópias cifradas dos arquivos em envio, de onde
    /// o envio retoma depois de bloqueio ou reinício (§7.5).
    pub(super) outgoing_dir: PathBuf,
    /// Diretório de dados do app para reabertura de banco e apagamento.
    pub(super) app_dir: PathBuf,
}

/// Acerta as linhas de saída que dependiam de estado só em memória.
///
/// Um envio de arquivo sem linha em `file_transfers` não retoma, e a mensagem
/// não pode continuar "Enviando…"; os que têm linha ficam como estão e retomam
/// em `Core::resume_transfers`. Já o texto em `Sending` perdeu a pista de se os bytes
/// saíram: ele vira `Unknown`, e só a pessoa o reenvia. Devolvê-lo à fila
/// recifraria uma mensagem que o par talvez já tenha, que é a duplicata da #67.
/// (`reset_session` age diferente, de propósito: a sessão que selou o texto
/// morreu, então o texto volta à fila e é recifrado na sessão nova.)
/// Falhar as transferências primeiro é defesa em profundidade: a marcação só
/// toca texto, mas assim nenhuma linha de arquivo parada em `Sending` escapa.
fn reset_inflight_state(store: &Store) {
    let _ = store.fail_pending_transfers();
    let _ = store.mark_sending_messages_unknown();
}

impl Core {
    /// Abre (criando na primeira execução) a identidade e o banco cifrado em
    /// `app_dir` — o diretório de dados privados do app, não um segredo.
    pub fn open(app_dir: String) -> Result<Core, FfiError> {
        let dir = Path::new(&app_dir);
        let master_secret = keyring::load_or_create_master_secret(dir)?;
        let store = Arc::new(Store::open(&dir.join(DB_FILE_NAME), &master_secret)?);
        let identity = store.load_or_create_identity()?;

        let message_events = Arc::new(Mutex::new(MessageEvents::default()));
        let expiry_wake = Arc::new(ExpiryWake::default());
        {
            let events = Arc::clone(&message_events);
            let wake = Arc::clone(&expiry_wake);
            store.set_message_observer(Arc::new(move |change| {
                if let Ok(events) = events.lock() {
                    events.emit(change);
                }
                // Mensagem nova, leitura e estado novo podem mudar o próximo
                // vencimento.
                wake.poke();
            }));
        }

        let core = Core {
            identity: RwLock::new(identity),
            store,
            sessions: Mutex::new(HashMap::new()),
            session_events: Mutex::new(SessionEvents::default()),
            transfers: Mutex::new(HashMap::new()),
            transfer_claims: Mutex::new(std::collections::HashSet::new()),
            agreed_upgrades: Mutex::new(HashMap::new()),
            unconfirmed_offers: Mutex::new(HashMap::new()),
            transfer_events: Mutex::new(TransferEvents::default()),
            notice_requests: Mutex::new(HashMap::new()),
            message_events: Arc::clone(&message_events),
            expiry_wake: Arc::clone(&expiry_wake),
            expiry_started: std::sync::atomic::AtomicBool::new(false),
            staging_dir: dir.join(STAGING_DIR_NAME),
            outgoing_dir: dir.join(OUTGOING_DIR_NAME),
            app_dir: dir.to_path_buf(),
        };
        core.maintain_transfers_at_rest();
        reset_inflight_state(&core.store);
        Ok(core)
    }

    /// Tranca a Core (D13 / F1): limpa e zera todas as sessões do ratchet em
    /// memória, descarta os handles de transferência (e com eles as chaves em
    /// RAM), fecha a conexão do SQLCipher e limpa a chave mestra nativa
    /// injetada. As transferências continuam no banco, no `.staging` e em
    /// `outgoing/`, cifradas, e retomam depois do desbloqueio (§7.5).
    ///
    /// Devolve um `FILE_REJECT` por oferta retida (§7.6.2), selado antes de
    /// as sessões sumirem, para o Dart enviar depois de trancar. Melhor esforço.
    pub fn lock(&self) -> Result<Vec<SealedNoticeDto>, FfiError> {
        let notices = self.seal_lock_notices();
        self.sessions
            .lock()
            .map_err(|_| FfiError::Internal)?
            .clear();
        // O Dart não pode seguir achando que há sessão estabelecida.
        self.publish_all_sessions();
        self.clear_unconfirmed_offers()?;
        // Quem espera é avisado só depois de os handles saírem: um aviso antes
        // acordaria o laço com o handle ainda lá, e ele voltaria a dormir o teto
        // inteiro sem segundo sinal. O contato se acha agora, com o banco aberto.
        let sending = self.send_pump_targets();
        self.transfers
            .lock()
            .map_err(|_| FfiError::Internal)?
            .clear();
        reset_inflight_state(&self.store);

        self.store.close()?;
        // De novo, com o banco já fechado: uma retomada que estava lendo o
        // arquivo durante o bloqueio pode ter inserido um handle depois da
        // primeira limpeza, e `install_handle` só recusa vendo o banco fechado.
        self.transfers
            .lock()
            .map_err(|_| FfiError::Internal)?
            .clear();
        for (contact, file_id) in sending {
            self.emit_chunk_released(contact, file_id);
        }
        keyring::clear_injected_master_secret();
        Ok(notices)
    }

    /// Destranca a Core após autenticação bem-sucedida: recarrega a chave
    /// mestre e reabre a conexão do SQLCipher. As transferências só voltam a
    /// andar em `Core::resume_transfers`, quando a sessão com o contato estiver
    /// de pé; aqui só se aplicam os prazos de retenção.
    pub fn unlock(&self) -> Result<(), FfiError> {
        let master_secret = keyring::load_or_create_master_secret(&self.app_dir)?;
        self.store
            .reopen(&self.app_dir.join(DB_FILE_NAME), &master_secret)?;
        // A thread de expiração esperava o banco voltar; o que venceu durante o
        // bloqueio sai agora.
        self.expiry_wake.poke();
        self.maintain_transfers_at_rest();
        Ok(())
    }

    /// Prazos de retenção e varredura de arquivos sem linha, em `open` e
    /// `unlock`. Melhor esforço: uma linha ruim não pode impedir o cofre de
    /// abrir, e o que falhar aqui é refeito na próxima abertura ou retomada.
    fn maintain_transfers_at_rest(&self) {
        let _ = self.enforce_transfer_deadlines();
        let _ = self.sweep_transfer_files();
    }

    /// Informa se a Core está trancada.
    pub fn is_locked(&self) -> bool {
        self.store.is_closed().unwrap_or(true)
    }

    /// Valida que a Core não está trancada antes de operações de negócio.
    pub(super) fn ensure_not_locked(&self) -> Result<(), FfiError> {
        if self.is_locked() {
            return Err(FfiError::Locked);
        }
        Ok(())
    }

    /// Apagamento de emergência (D13 / F2): crypto-shredding da chave mestra,
    /// remoção física dos arquivos do banco SQLite e limpeza dos diretórios staging e received.
    pub fn emergency_erase(&self) -> Result<(), FfiError> {
        let _ = self.lock();
        keyring::delete_master_secret(&self.app_dir)?;
        let db_path = self.app_dir.join(DB_FILE_NAME);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(self.app_dir.join("viska.sqlite3-wal"));
        let _ = std::fs::remove_file(self.app_dir.join("viska.sqlite3-shm"));
        let _ = std::fs::remove_dir_all(&self.staging_dir);
        let _ = std::fs::create_dir_all(&self.staging_dir);
        let _ = std::fs::remove_dir_all(&self.outgoing_dir);
        let received_dir = self.app_dir.join("received");
        let _ = std::fs::remove_dir_all(&received_dir);
        let _ = std::fs::create_dir_all(&received_dir);
        Ok(())
    }

    /// Define o tempo de expiração (TTL em segundos) para mensagens efêmeras com o contato.
    pub fn set_ephemeral_ttl(
        &self,
        contact_device_id: Vec<u8>,
        ttl_secs: i64,
    ) -> Result<(), FfiError> {
        self.ensure_not_locked()?;
        let device_id: [u8; 16] = contact_device_id
            .try_into()
            .map_err(|_| FfiError::Internal)?;
        self.store.set_ephemeral_ttl(&device_id, ttl_secs)?;
        Ok(())
    }

    /// Consulta o TTL efêmero configurado para o contato.
    pub fn get_ephemeral_ttl(&self, contact_device_id: Vec<u8>) -> Result<i64, FfiError> {
        self.ensure_not_locked()?;
        let device_id: [u8; 16] = contact_device_id
            .try_into()
            .map_err(|_| FfiError::Internal)?;
        Ok(self.store.get_ephemeral_ttl(&device_id)?)
    }

    /// Marca uma mensagem como lida, disparando o temporizador de expiração.
    pub fn mark_message_read(&self, message_id: i64) -> Result<(), FfiError> {
        self.ensure_not_locked()?;
        let now = viska_proto::util::time::unix_seconds() as i64;
        self.store.mark_message_read(message_id, now)?;
        // Ler arma o prazo da mensagem efêmera, que nenhum evento de linha avisa.
        self.expiry_wake.poke();
        Ok(())
    }

    /// Pede à thread de expiração que reconte o próximo vencimento. O sono dela
    /// usa relógio monotônico, que o Linux/Android não conta com o aparelho
    /// suspenso: ao voltar do segundo plano o Dart chama isto para o que venceu
    /// enquanto dormia sair já, em vez de esperar o resto do sono.
    pub fn check_message_expiry(&self) {
        self.expiry_wake.poke();
    }

    /// Os 145 bytes do QR Code desta identidade.
    pub fn my_qr_payload(&self) -> Vec<u8> {
        let id = self.identity.read().unwrap();
        pairing::encode_qr(&id).to_vec()
    }

    /// Valida o payload lido pela câmera ou recebido por proximidade e persiste o contato.
    pub fn pair_from_qr(
        &self,
        payload: Vec<u8>,
        nickname: Option<String>,
    ) -> Result<ContactDto, FfiError> {
        self.ensure_not_locked()?;
        let id = self.identity.read().map_err(|_| FfiError::Internal)?;
        let candidate = pairing::decode_qr(&payload, &id.public())?;
        let suite_id = *payload.first().ok_or(FfiError::QrMalformed)?;
        let paired_at = viska_proto::util::time::unix_seconds() as i64;
        self.store.insert_contact_with_suite(
            &candidate,
            paired_at,
            nickname.as_deref(),
            suite_id,
        )?;

        Ok(ContactDto::from_identity(
            &candidate, paired_at, nickname, false,
        ))
    }

    /// Re-pareamento presencial com um contato existente (§10, D24):
    /// atualiza as chaves criptográficas e a suíte, mantendo histórico de mensagens e apelido.
    pub fn repair_from_qr(&self, payload: Vec<u8>) -> Result<ContactDto, FfiError> {
        self.ensure_not_locked()?;
        let id = self.identity.read().map_err(|_| FfiError::Internal)?;
        let candidate = pairing::decode_qr(&payload, &id.public())?;
        let suite_id = *payload.first().ok_or(FfiError::QrMalformed)?;
        self.store.update_contact_keys(&candidate, suite_id)?;

        // Invalida sessões e propostas de upgrade em memória para este contato,
        // garantindo que a próxima abertura de sessão use as chaves e suíte novas (§10, D24).
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.remove(&candidate.device_id);
        }
        self.publish_session(&candidate.device_id);
        if let Ok(mut upgrades) = self.agreed_upgrades.lock() {
            upgrades.remove(&candidate.device_id);
        }

        let (contact, paired_at, nickname, is_verified) = self
            .store
            .find_contact(&candidate.device_id)?
            .ok_or(FfiError::ContactNotFound)?;
        Ok(ContactDto::from_identity(
            &contact,
            paired_at,
            nickname,
            is_verified,
        ))
    }

    /// Todos os contatos já pareados.
    pub fn list_contacts(&self) -> Result<Vec<ContactDto>, FfiError> {
        self.ensure_not_locked()?;
        let contacts = self.store.list_contacts()?;
        Ok(contacts
            .into_iter()
            .map(|(identity, paired_at, nickname, is_verified)| {
                ContactDto::from_identity(&identity, paired_at, nickname, is_verified)
            })
            .collect())
    }

    /// Safety number entre esta identidade e um contato já pareado.
    pub fn safety_number(&self, contact_device_id: Vec<u8>) -> Result<SafetyNumberDto, FfiError> {
        self.ensure_not_locked()?;
        let device_id: [u8; 16] = contact_device_id
            .try_into()
            .map_err(|_| FfiError::Internal)?;
        let (contact, _, _, _) = self
            .store
            .find_contact(&device_id)?
            .ok_or(FfiError::ContactNotFound)?;

        let id = self.identity.read().map_err(|_| FfiError::Internal)?;
        let number = SafetyNumber::compute(&id.public(), &contact);
        Ok(SafetyNumberDto {
            digits: number.to_display_string(),
            words: number.to_words_display_string(),
        })
    }

    /// Define se o contato foi verificado (true/false) após conferência do Safety Number.
    pub fn verify_contact(
        &self,
        contact_device_id: Vec<u8>,
        verified: bool,
    ) -> Result<(), FfiError> {
        self.ensure_not_locked()?;
        let device_id: [u8; 16] = contact_device_id
            .try_into()
            .map_err(|_| FfiError::Internal)?;
        let current_sn = if verified {
            let sn = self.safety_number(device_id.to_vec())?;
            Some(sn.digits)
        } else {
            None
        };

        self.store
            .set_contact_verified(&device_id, verified, current_sn.as_deref())?;
        Ok(())
    }

    /// Retorna se o contato está com status verificado.
    pub fn is_contact_verified(&self, contact_device_id: Vec<u8>) -> Result<bool, FfiError> {
        self.ensure_not_locked()?;
        let device_id: [u8; 16] = contact_device_id
            .try_into()
            .map_err(|_| FfiError::Internal)?;

        let (verified, _) = self.store.get_contact_verified_status(&device_id)?;
        Ok(verified)
    }

    /// Verifica se as chaves criptográficas do contato mudaram desde a última verificação.
    pub fn is_key_changed(&self, contact_device_id: Vec<u8>) -> Result<bool, FfiError> {
        self.ensure_not_locked()?;
        let device_id: [u8; 16] = contact_device_id
            .try_into()
            .map_err(|_| FfiError::Internal)?;

        let (_, saved_sn) = self.store.get_contact_verified_status(&device_id)?;
        if let Some(saved) = saved_sn {
            let current_sn = self.safety_number(device_id.to_vec())?;
            let current_digits_norm = current_sn.digits.replace(' ', "");
            let saved_digits_norm = saved.replace(' ', "");
            if current_digits_norm != saved_digits_norm {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Apelido desta identidade local, se configurado.
    pub fn my_nickname(&self) -> Result<Option<String>, FfiError> {
        self.ensure_not_locked()?;
        Ok(self.store.get_config("my_nickname")?)
    }

    /// Define ou altera o apelido desta identidade local.
    pub fn set_my_nickname(&self, nickname: String) -> Result<(), FfiError> {
        self.ensure_not_locked()?;
        self.store.set_config("my_nickname", &nickname)?;
        Ok(())
    }

    /// Consulta chave de configuração arbitrária.
    pub fn get_config(&self, key: String) -> Result<Option<String>, FfiError> {
        self.ensure_not_locked()?;
        Ok(self.store.get_config(&key)?)
    }

    /// Define chave de configuração arbitrária.
    pub fn set_config(&self, key: String, value: String) -> Result<(), FfiError> {
        self.ensure_not_locked()?;
        self.store.set_config(&key, &value)?;
        Ok(())
    }

    /// Consulta o teto de tamanho de arquivo em bytes para aceitação automática.
    /// Retorna `DEFAULT_AUTO_ACCEPT_FILE_SIZE_LIMIT` se não configurado.
    pub fn auto_accept_file_size_limit(&self) -> Result<u64, FfiError> {
        self.ensure_not_locked()?;
        if let Some(val_str) = self
            .store
            .get_config(crate::ffi::transfer::CONFIG_KEY_AUTO_ACCEPT_FILE_SIZE_LIMIT)?
        {
            if let Ok(limit) = val_str.trim().parse::<u64>() {
                return Ok(limit);
            }
        }
        Ok(crate::ffi::transfer::DEFAULT_AUTO_ACCEPT_FILE_SIZE_LIMIT)
    }

    /// Define o teto de tamanho de arquivo em bytes para aceitação automática.
    pub fn set_auto_accept_file_size_limit(&self, limit_bytes: u64) -> Result<(), FfiError> {
        self.ensure_not_locked()?;
        self.store.set_config(
            crate::ffi::transfer::CONFIG_KEY_AUTO_ACCEPT_FILE_SIZE_LIMIT,
            &limit_bytes.to_string(),
        )?;
        Ok(())
    }

    /// Altera o apelido local de um contato já pareado.
    pub fn set_contact_nickname(
        &self,
        contact_device_id: Vec<u8>,
        nickname: String,
    ) -> Result<(), FfiError> {
        self.ensure_not_locked()?;
        let device_id: [u8; 16] = contact_device_id
            .try_into()
            .map_err(|_| FfiError::Internal)?;
        self.store.update_contact_nickname(&device_id, &nickname)?;
        Ok(())
    }

    /// Código numérico de 6 dígitos (SAS) para confirmação presencial de segurança
    /// entre aparelhos próximos em pareamento.
    pub fn compute_sas_code(&self, peer_payload: Vec<u8>) -> Result<String, FfiError> {
        self.ensure_not_locked()?;
        let id = self.identity.read().map_err(|_| FfiError::Internal)?;
        let candidate = pairing::decode_qr(&peer_payload, &id.public())?;
        let number = SafetyNumber::compute(&id.public(), &candidate);
        let digits_raw = number.to_display_string().replace(' ', "");
        let sas = if digits_raw.len() >= 6 {
            digits_raw[0..6].to_string()
        } else {
            format!("{:06}", 0)
        };
        Ok(sas)
    }

    /// Adiciona uma reação emoji a uma mensagem persistida (Fase 9).
    pub fn add_reaction(
        &self,
        contact_device_id: [u8; 16],
        target_msg_id: i64,
        emoji: String,
    ) -> Result<(), FfiError> {
        self.ensure_not_locked()?;
        let now = viska_proto::util::time::unix_seconds() as i64;
        self.store
            .add_reaction(target_msg_id, &contact_device_id, &emoji, now)?;
        Ok(())
    }

    /// Adiciona uma reação emoji a uma mensagem persistida buscando pelo identificador global (Fase 9).
    pub fn add_reaction_by_global_id(
        &self,
        contact_device_id: [u8; 16],
        target_global_id: String,
        emoji: String,
    ) -> Result<bool, FfiError> {
        self.ensure_not_locked()?;
        let now = viska_proto::util::time::unix_seconds() as i64;
        let matched = self.store.add_reaction_by_target(
            &target_global_id,
            &contact_device_id,
            &emoji,
            now,
        )?;
        Ok(matched.is_some())
    }

    /// Exporta backup cifrado com frase mnemônica de 24 palavras (BIP-39).
    pub fn export_encrypted_backup(&self, dest_path: String) -> Result<String, FfiError> {
        self.ensure_not_locked()?;
        let _ = self.store.checkpoint();
        let db_path = self.app_dir.join(DB_FILE_NAME);
        let db_bytes = std::fs::read(&db_path).map_err(|_| FfiError::Internal)?;
        let master_secret = keyring::load_or_create_master_secret(&self.app_dir)?;

        let mut bundle = Zeroizing::new(Vec::with_capacity(32 + db_bytes.len()));
        bundle.extend_from_slice(master_secret.as_bytes());
        bundle.extend_from_slice(&db_bytes);

        let mnemonic = viska_proto::backup::export_backup_to_file(&bundle, Path::new(&dest_path))
            .map_err(|_| FfiError::Internal)?;
        Ok(mnemonic)
    }

    /// Restaura backup cifrado a partir de frase mnemônica de 24 palavras e arquivo .viskasafe.
    pub fn restore_encrypted_backup(
        &self,
        src_path: String,
        mnemonic: String,
    ) -> Result<(), FfiError> {
        self.ensure_not_locked()?;
        let bundle = Zeroizing::new(
            viska_proto::backup::restore_backup_from_file(Path::new(&src_path), &mnemonic)
                .map_err(|_| FfiError::FileCorrupted)?,
        );
        if bundle.len() < 32 {
            return Err(FfiError::FileCorrupted);
        }
        let mut restored_master_secret = Zeroizing::new([0u8; 32]);
        restored_master_secret.copy_from_slice(&bundle[..32]);
        let db_bytes = &bundle[32..];

        let _ = self.lock();

        let master_key_path = self.app_dir.join("master.key");
        let _ = std::fs::remove_file(&master_key_path);
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&master_key_path)
                .map_err(|_| FfiError::Internal)?;
            file.write_all(restored_master_secret.as_slice())
                .map_err(|_| FfiError::Internal)?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&master_key_path, restored_master_secret.as_slice())
                .map_err(|_| FfiError::Internal)?;
        }
        // Zera já, antes das operações de arquivo seguintes, em vez de esperar o fim do escopo.
        drop(restored_master_secret);

        let db_path = self.app_dir.join(DB_FILE_NAME);
        let write_res = std::fs::write(&db_path, db_bytes);
        let _ = std::fs::remove_file(self.app_dir.join("viska.sqlite3-wal"));
        let _ = std::fs::remove_file(self.app_dir.join("viska.sqlite3-shm"));
        // Precisa vir antes do `?` abaixo e do `unlock()`: o bundle tem seed e chave mestra.
        drop(bundle);
        write_res.map_err(|_| FfiError::Internal)?;

        self.unlock()?;
        if let Ok(new_id) = self.store.load_or_create_identity() {
            let mut id_guard = self.identity.write().map_err(|_| FfiError::Internal)?;
            *id_guard = new_id;
        }
        self.sessions
            .lock()
            .map_err(|_| FfiError::Internal)?
            .clear();
        // A identidade mudou: o Dart não pode seguir achando que há sessão.
        self.publish_all_sessions();
        self.transfers
            .lock()
            .map_err(|_| FfiError::Internal)?
            .clear();
        Ok(())
    }
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Core(<opaco>)")
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        // Sem isto a thread de expiração dormiria para sempre segurando o `Store`.
        self.expiry_wake.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_core(dir: &tempfile::TempDir) -> Core {
        Core::open(dir.path().to_str().unwrap().to_string()).unwrap()
    }

    #[test]
    fn open_core_generates_identity_on_first_run() {
        let dir = tempfile::tempdir().unwrap();
        let core = open_core(&dir);
        let id = core.identity.read().unwrap().public();

        assert_eq!(id.device_id.len(), 16);
        assert_eq!(id.signing.len(), 32);
    }

    #[test]
    fn full_pairing_between_two_cores() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let core_a = open_core(&dir_a);
        let core_b = open_core(&dir_b);

        let contact_of_a_seen_by_b = core_b
            .pair_from_qr(core_a.my_qr_payload(), Some("Alice".to_string()))
            .unwrap();
        let contact_of_b_seen_by_a = core_a
            .pair_from_qr(core_b.my_qr_payload(), Some("Bob".to_string()))
            .unwrap();

        assert_eq!(
            contact_of_a_seen_by_b.signing_pubkey,
            core_a.identity.read().unwrap().public().signing
        );
        assert_eq!(contact_of_a_seen_by_b.nickname.as_deref(), Some("Alice"));
        assert_eq!(
            contact_of_b_seen_by_a.signing_pubkey,
            core_b.identity.read().unwrap().public().signing
        );
        assert_eq!(contact_of_b_seen_by_a.nickname.as_deref(), Some("Bob"));

        // Altera apelido de contato
        core_a
            .set_contact_nickname(core_b.my_device_id(), "Bob Amigo".to_string())
            .unwrap();
        let contacts_a = core_a.list_contacts().unwrap();
        assert_eq!(contacts_a[0].nickname.as_deref(), Some("Bob Amigo"));

        // Configuração de apelido próprio
        assert_eq!(core_a.my_nickname().unwrap(), None);
        core_a.set_my_nickname("Alice Santos".to_string()).unwrap();
        assert_eq!(
            core_a.my_nickname().unwrap().as_deref(),
            Some("Alice Santos")
        );

        // SAS de 6 dígitos calculado é idêntico em A e B
        let sas_a = core_a.compute_sas_code(core_b.my_qr_payload()).unwrap();
        let sas_b = core_b.compute_sas_code(core_a.my_qr_payload()).unwrap();
        assert_eq!(sas_a.len(), 6);
        assert_eq!(sas_a, sas_b);
    }

    #[test]
    fn self_pairing_maps_to_dedicated_variant() {
        let dir = tempfile::tempdir().unwrap();
        let core = open_core(&dir);

        assert_eq!(
            core.pair_from_qr(core.my_qr_payload(), None),
            Err(FfiError::SelfPairing)
        );
    }

    #[test]
    fn wrong_sized_qr_maps_to_qr_malformed() {
        // A construção de um QR forjado com assinatura válida (chave DH de
        // ordem baixa, resignada) exige `LocalIdentity::sign`, que é
        // `pub(crate)` dentro de `viska_proto` — de propósito, para que nada
        // fora daquele crate possa assinar (ver D1). Esse cenário específico
        // já está coberto, com a chave a mais, em
        // `viska_proto::crypto::pairing::tests::rejeita_chave_x25519_de_ordem_baixa`;
        // o que cabe testar aqui, na fronteira FFI, é só o mapeamento de erro
        // (`ffi::error::tests`) e a integração com o banco, não a criptografia.
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let core_a = open_core(&dir_a);
        let core_b = open_core(&dir_b);

        let mut payload = core_a.my_qr_payload();
        payload.pop();

        assert_eq!(
            core_b.pair_from_qr(payload, None),
            Err(FfiError::QrMalformed)
        );
    }

    #[test]
    fn paired_contact_produces_same_safety_number_on_both_sides() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let core_a = open_core(&dir_a);
        let core_b = open_core(&dir_b);

        core_b.pair_from_qr(core_a.my_qr_payload(), None).unwrap();
        core_a.pair_from_qr(core_b.my_qr_payload(), None).unwrap();

        let sn_a = core_a
            .safety_number(core_b.identity.read().unwrap().public().device_id.to_vec())
            .unwrap();
        let sn_b = core_b
            .safety_number(core_a.identity.read().unwrap().public().device_id.to_vec())
            .unwrap();

        assert_eq!(sn_a, sn_b);
    }

    #[test]
    fn locking_and_unlocking_core_rejects_calls_while_locked() {
        let dir = tempfile::tempdir().unwrap();
        let core = open_core(&dir);

        assert!(!core.is_locked());
        core.lock().unwrap();
        assert!(core.is_locked());

        // Operações no cofre devem falhar imediatamente com FfiError::Locked
        assert_eq!(core.list_contacts(), Err(FfiError::Locked));
        assert_eq!(core.pair_from_qr(vec![0; 145], None), Err(FfiError::Locked));

        // Desbloqueio reabre a conexão do cofre
        core.unlock().unwrap();
        assert!(!core.is_locked());
        assert_eq!(core.list_contacts().unwrap(), vec![]);
    }

    #[test]
    fn configuration_and_query_of_ephemeral_ttl_per_contact() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let core_a = open_core(&dir_a);
        let core_b = open_core(&dir_b);

        let contact = core_a.pair_from_qr(core_b.my_qr_payload(), None).unwrap();

        // Inicialmente nenhum TTL configurado (0 = desativado)
        assert_eq!(
            core_a.get_ephemeral_ttl(contact.device_id.clone()).unwrap(),
            0
        );

        // Define 1 hora (3600 segundos)
        core_a
            .set_ephemeral_ttl(contact.device_id.clone(), 3600)
            .unwrap();
        assert_eq!(
            core_a.get_ephemeral_ttl(contact.device_id.clone()).unwrap(),
            3600
        );

        // Desativa TTL (0)
        core_a
            .set_ephemeral_ttl(contact.device_id.clone(), 0)
            .unwrap();
        assert_eq!(core_a.get_ephemeral_ttl(contact.device_id).unwrap(), 0);
    }

    #[test]
    fn emergency_erase_destroys_database_and_locks_core() {
        let dir = tempfile::tempdir().unwrap();
        let core = open_core(&dir);

        let db_path = dir.path().join("viska.sqlite3");
        assert!(db_path.exists());

        let received_dir = dir.path().join("received");
        std::fs::create_dir_all(&received_dir).unwrap();
        let test_file = received_dir.join("viska-recv-123.bin");
        std::fs::write(&test_file, b"secret content").unwrap();
        assert!(test_file.exists());

        core.emergency_erase().unwrap();

        assert!(core.is_locked());
        assert!(!db_path.exists());
        assert!(!test_file.exists());
        assert_eq!(core.list_contacts(), Err(FfiError::Locked));
    }

    #[test]
    fn restoring_a_backup_announces_that_sessions_are_gone() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let dir_c = tempfile::tempdir().unwrap();
        let core_a = open_core(&dir_a);
        let core_b = open_core(&dir_b);
        let core_c = open_core(&dir_c);
        let backup_path = dir_a.path().join("backup.viskasafe");
        let mnemonic = core_a
            .export_encrypted_backup(backup_path.to_str().unwrap().to_string())
            .unwrap();
        let contact = core_c.pair_from_qr(core_b.my_qr_payload(), None).unwrap();
        core_c.ensure_session(contact.device_id.clone()).unwrap();
        let seen: std::sync::Arc<std::sync::Mutex<Vec<crate::ffi::types::SessionStateEventDto>>> =
            Default::default();
        let sink_seen = std::sync::Arc::clone(&seen);
        core_c
            .set_session_event_sink(Box::new(move |e| sink_seen.lock().unwrap().push(e)))
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);

        core_c
            .restore_encrypted_backup(backup_path.to_str().unwrap().to_string(), mnemonic)
            .unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen.last().unwrap().state, None);
    }

    #[test]
    fn backup_export_and_restore_roundtrip() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let core_a = open_core(&dir_a);
        let core_b = open_core(&dir_b);

        core_a.set_my_nickname("Alice".to_string()).unwrap();
        let contact = core_a
            .pair_from_qr(core_b.my_qr_payload(), Some("Bob".to_string()))
            .unwrap();
        core_a
            .set_ephemeral_ttl(contact.device_id.clone(), 300)
            .unwrap();

        // Exporta backup
        let backup_path = dir_a.path().join("backup.viskasafe");
        let mnemonic = core_a
            .export_encrypted_backup(backup_path.to_str().unwrap().to_string())
            .unwrap();
        let words: Vec<&str> = mnemonic.split_whitespace().collect();
        assert_eq!(words.len(), 24);
        assert!(backup_path.exists());

        // Restauração com mnemonic errado falha
        let dir_c = tempfile::tempdir().unwrap();
        let core_c = open_core(&dir_c);
        let mut wrong_words = words.clone();
        wrong_words[0] = if wrong_words[0] == "casa" {
            "mesa"
        } else {
            "casa"
        };
        assert_eq!(
            core_c.restore_encrypted_backup(
                backup_path.to_str().unwrap().to_string(),
                wrong_words.join(" "),
            ),
            Err(FfiError::FileCorrupted)
        );

        // Restauração com bytes adulterados falha
        let mut tampered_bytes = std::fs::read(&backup_path).unwrap();
        let last_idx = tampered_bytes.len() - 1;
        tampered_bytes[last_idx] ^= 0x55;
        let tampered_path = dir_a.path().join("tampered.viskasafe");
        std::fs::write(&tampered_path, &tampered_bytes).unwrap();
        assert_eq!(
            core_c.restore_encrypted_backup(
                tampered_path.to_str().unwrap().to_string(),
                mnemonic.clone(),
            ),
            Err(FfiError::FileCorrupted)
        );

        // Restauração correta em core_c
        core_c
            .restore_encrypted_backup(backup_path.to_str().unwrap().to_string(), mnemonic)
            .unwrap();

        assert_eq!(core_c.my_nickname().unwrap().as_deref(), Some("Alice"));
        assert_eq!(core_c.my_device_id(), core_a.my_device_id());
        let contacts_c = core_c.list_contacts().unwrap();
        assert_eq!(contacts_c.len(), 1);
        assert_eq!(contacts_c[0].nickname.as_deref(), Some("Bob"));
        assert_eq!(
            core_c
                .get_ephemeral_ttl(contacts_c[0].device_id.clone())
                .unwrap(),
            300
        );
    }

    #[test]
    fn contact_verification_and_key_change_detection() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let core_a = open_core(&dir_a);
        let core_b = open_core(&dir_b);

        let contact = core_a
            .pair_from_qr(core_b.my_qr_payload(), Some("Bob".to_string()))
            .unwrap();
        let dev_id: [u8; 16] = contact.device_id.clone().try_into().unwrap();
        assert!(!contact.is_verified);
        assert!(!core_a
            .is_contact_verified(contact.device_id.clone())
            .unwrap());
        assert!(!core_a.is_key_changed(contact.device_id.clone()).unwrap());

        // Verifica o contato
        core_a.verify_contact(dev_id.to_vec(), true).unwrap();
        assert!(core_a
            .is_contact_verified(contact.device_id.clone())
            .unwrap());
        assert!(!core_a.is_key_changed(contact.device_id.clone()).unwrap());

        let list = core_a.list_contacts().unwrap();
        assert!(list[0].is_verified);

        // Se Bob regenerar identidade e re-parear (simulando chave alterada / MITM)
        let dir_b_fake = tempfile::tempdir().unwrap();
        let core_b_fake = open_core(&dir_b_fake);
        let fake_public = core_b_fake.identity.read().unwrap().public();
        let fake_contact_with_same_id = viska_proto::crypto::identity::PublicIdentity {
            device_id: dev_id,
            signing: fake_public.signing,
            dh: fake_public.dh,
        };
        core_a
            .store
            .update_contact_keys(&fake_contact_with_same_id, 2)
            .unwrap();

        // Agora is_verified foi revogado para false e is_key_changed deve detectar true!
        assert!(!core_a
            .is_contact_verified(contact.device_id.clone())
            .unwrap());
        assert!(core_a.is_key_changed(contact.device_id.clone()).unwrap());

        // Re-verificando o contato atualiza o Safety Number gravado e limpa o alerta
        core_a.verify_contact(dev_id.to_vec(), true).unwrap();
        assert!(core_a
            .is_contact_verified(contact.device_id.clone())
            .unwrap());
        assert!(!core_a.is_key_changed(contact.device_id.clone()).unwrap());
    }

    #[test]
    fn reactions_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let core = open_core(&dir);

        // Insere contato e mensagem para testar reação
        let dir_b = tempfile::tempdir().unwrap();
        let core_b = open_core(&dir_b);
        let contact = core
            .pair_from_qr(core_b.my_qr_payload(), Some("Bob".to_string()))
            .unwrap();
        let dev_id: [u8; 16] = contact.device_id.try_into().unwrap();

        let msg_id = core
            .store
            .insert_pending_message(
                &dev_id,
                viska_proto::wire::packet_type::PacketType::MsgText,
                "Olá!",
                1000,
            )
            .unwrap();

        // Adiciona reação via Core
        core.add_reaction(dev_id, msg_id, "❤️".to_string()).unwrap();
        let reactions = core.store.get_reactions(msg_id).unwrap();
        assert_eq!(reactions, vec!["❤️".to_string()]);
    }

    #[test]
    fn pair_from_qr_rejects_new_keys_for_existing_device_id() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let core_a = open_core(&dir_a);
        let core_b = open_core(&dir_b);

        // Pareamento inicial legítimo de Bob no dispositivo de Alice
        let bob_payload = core_b.my_qr_payload();
        let bob_contact = core_a
            .pair_from_qr(bob_payload, Some("Bob".to_string()))
            .unwrap();
        let original_signing = bob_contact.signing_pubkey.clone();
        let original_dh = bob_contact.dh_pubkey.clone();

        // Atacante tenta re-parear com o mesmo device_id de Bob, mas com chaves geradas por outro nó
        let bob_dev_id: [u8; 16] = bob_contact.device_id.clone().try_into().unwrap();
        let attacker_identity = viska_proto::crypto::identity::LocalIdentity::from_parts(
            bob_dev_id, [0x42; 32], [0x24; 32],
        );
        let forged_payload = viska_proto::crypto::pairing::encode_qr(&attacker_identity);

        // Alice tenta parear com o payload forjado com novas chaves para o mesmo device_id
        let err = core_a
            .pair_from_qr(forged_payload.to_vec(), Some("Atacante".to_string()))
            .unwrap_err();
        assert_eq!(err, FfiError::ContactKeyMismatch);

        // Garante que as chaves antigas de Bob foram mantidas intactas no banco
        let contacts = core_a.list_contacts().unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].device_id, bob_contact.device_id);
        assert_eq!(contacts[0].signing_pubkey, original_signing);
        assert_eq!(contacts[0].dh_pubkey, original_dh);
        assert_eq!(contacts[0].nickname.as_deref(), Some("Bob"));
    }

    #[test]
    fn repair_from_qr_end_to_end_upgrades_suite_evicts_stale_session_and_preserves_history() {
        use viska_proto::crypto::identity::LocalIdentity;
        use viska_proto::crypto::pairing::encode_qr_with_suite;
        use viska_proto::crypto::suite::{set_suite_retired, set_test_suite_v2_enabled, Suite};

        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let core_a = open_core(&dir_a);
        let core_b = open_core(&dir_b);

        // Pareamento inicial legítimo na Suíte 1
        let bob_payload = core_b.my_qr_payload();
        let alice_payload = core_a.my_qr_payload();
        let bob_contact = core_a
            .pair_from_qr(bob_payload, Some("Amigo Bob".to_string()))
            .unwrap();
        let alice_contact = core_b
            .pair_from_qr(alice_payload, Some("Alice".to_string()))
            .unwrap();

        let bob_dev_id = bob_contact.device_id.clone();
        let alice_dev_id = alice_contact.device_id.clone();

        // Alice verifica Bob presencialmente
        core_a.verify_contact(bob_dev_id.clone(), true).unwrap();
        assert!(core_a.is_contact_verified(bob_dev_id.clone()).unwrap());

        // Estabelece sessão e troca mensagens na Suíte 1
        let status_a = core_a.ensure_session(bob_dev_id.clone()).unwrap();
        let status_b = core_b.ensure_session(alice_dev_id.clone()).unwrap();
        let (initiator_core, initiator_peer, responder_core, responder_peer, init_bytes) =
            match (status_a.outgoing_handshake, status_b.outgoing_handshake) {
                (Some(init), None) => (
                    &core_a,
                    bob_dev_id.clone(),
                    &core_b,
                    alice_dev_id.clone(),
                    init,
                ),
                (None, Some(init)) => (
                    &core_b,
                    alice_dev_id.clone(),
                    &core_a,
                    bob_dev_id.clone(),
                    init,
                ),
                other => panic!("exatamente um dos dois deveria ser iniciador: {other:?}"),
            };
        let resp_bytes = responder_core
            .feed_handshake(responder_peer.clone(), init_bytes)
            .unwrap()
            .unwrap();
        initiator_core
            .feed_handshake(initiator_peer.clone(), resp_bytes)
            .unwrap();

        // Envia mensagem antes da aposentadoria (o iniciador do ratchet possui sending_chain pronta imediatamente)
        let sealed_before = initiator_core
            .seal_outgoing_text(initiator_peer.clone(), "msg pre-reparo".to_string())
            .unwrap()
            .bytes
            .unwrap();
        responder_core
            .decrypt_incoming(responder_peer.clone(), sealed_before)
            .unwrap();

        let msgs_before = core_a.list_messages(bob_dev_id.clone()).unwrap();
        assert_eq!(msgs_before.len(), 1);

        // Agora a Suíte 1 é declarada aposentada no ecossistema
        set_suite_retired(1, true);
        set_test_suite_v2_enabled(true);

        // Bob gera novas chaves e suíte 2 mantendo o mesmo device_id
        let bob_dev_bytes: [u8; 16] = bob_dev_id.clone().try_into().unwrap();
        let bob_v2_id = LocalIdentity::from_parts(bob_dev_bytes, [0x33; 32], [0x44; 32]);
        let bob_v2_payload = encode_qr_with_suite(&bob_v2_id, Suite::TestV2);

        // Alice re-pareia Bob presencialmente com repair_from_qr
        let repaired = core_a.repair_from_qr(bob_v2_payload.to_vec()).unwrap();
        assert_eq!(repaired.device_id, bob_dev_id);
        assert_eq!(
            repaired.nickname.as_deref(),
            Some("Amigo Bob"),
            "apelido deve ser preservado"
        );
        assert!(!repaired.is_verified, "is_verified deve ser resetado");
        assert!(!core_a.is_contact_verified(bob_dev_id.clone()).unwrap());
        assert!(
            core_a.is_key_changed(bob_dev_id.clone()).unwrap(),
            "mudança de chave deve ser detectada"
        );

        // Histórico de mensagens anteriores de Alice permanece intacto
        let msgs_preserved = core_a.list_messages(bob_dev_id.clone()).unwrap();
        assert_eq!(msgs_preserved.len(), 1);
        assert_eq!(msgs_preserved[0].body, "msg pre-reparo");

        // Alice abre sessão com Bob: como repair_from_qr removeu a sessão velha da RAM,
        // uma sessão nova é criada usando a Suíte 2 recém-gravada!
        // Criamos um novo Core B2 para Bob com a nova identidade v2
        let dir_b2 = tempfile::tempdir().unwrap();
        let core_b2 = open_core(&dir_b2);
        // Atualiza a identidade em B2 para bob_v2_id
        *core_b2.identity.write().unwrap() = bob_v2_id;
        // B2 pareia com Alice na suíte 2
        let alice_v2_payload =
            encode_qr_with_suite(&core_a.identity.read().unwrap(), Suite::TestV2);
        core_b2
            .pair_from_qr(alice_v2_payload.to_vec(), Some("Alice".to_string()))
            .unwrap();

        let status_v2_a = core_a.ensure_session(bob_dev_id.clone()).unwrap();
        let status_v2_b = core_b2.ensure_session(alice_dev_id.clone()).unwrap();
        let (init_v2_core, init_v2_peer, resp_v2_core, resp_v2_peer, init_v2_bytes) = match (
            status_v2_a.outgoing_handshake,
            status_v2_b.outgoing_handshake,
        ) {
            (Some(init), None) => (
                &core_a,
                bob_dev_id.clone(),
                &core_b2,
                alice_dev_id.clone(),
                init,
            ),
            (None, Some(init)) => (
                &core_b2,
                alice_dev_id.clone(),
                &core_a,
                bob_dev_id.clone(),
                init,
            ),
            other => panic!("exatamente um dos dois deveria ser iniciador: {other:?}"),
        };
        assert_eq!(init_v2_bytes[0], 2, "INIT deve ser emitida na Suíte 2");

        let resp_v2_bytes = resp_v2_core
            .feed_handshake(resp_v2_peer.clone(), init_v2_bytes)
            .unwrap()
            .unwrap();
        assert_eq!(resp_v2_bytes[0], 2, "RESP deve ser emitida na Suíte 2");
        init_v2_core
            .feed_handshake(init_v2_peer.clone(), resp_v2_bytes)
            .unwrap();

        // Troca mensagem com sucesso na Suíte 2 (iniciador envia primeiro pacote com envio estabelecido)
        let sealed_v2 = init_v2_core
            .seal_outgoing_text(init_v2_peer.clone(), "ola na suite 2".to_string())
            .unwrap()
            .bytes
            .unwrap();
        let incoming_v2 = resp_v2_core
            .decrypt_incoming(resp_v2_peer.clone(), sealed_v2)
            .unwrap()
            .unwrap();
        assert_eq!(incoming_v2.body, "ola na suite 2");

        // Limpeza
        set_suite_retired(1, false);
        set_test_suite_v2_enabled(false);
    }
}
