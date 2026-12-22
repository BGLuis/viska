//! Persistência cifrada — banco SQLCipher dentro do núcleo Rust (D7).
//!
//! O banco nunca é aberto pelo lado Dart: `Store` guarda a `rusqlite::Connection`
//! e só devolve tipos já decodificados. A chave de cifragem em repouso deriva de
//! [`kdf::context::DATABASE`] a partir do segredo mestre entregue por
//! [`keyring`] — nunca de uma senha de usuário nem de nada que atravesse o FFI.

mod contacts;
mod identity;
pub mod keyring;
pub mod messages;
mod schema;
pub mod transfers;

use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use rusqlite::OptionalExtension;
use zeroize::Zeroizing;

use crate::crypto::identity::{LocalIdentity, PublicIdentity};
use crate::crypto::kdf;
use crate::wire::packet_type::PacketType;
use crate::{Error, Result};

/// Banco de dados cifrado de um dispositivo: identidade local e contatos.
///
/// A conexão fica atrás de um `Mutex`: `rusqlite::Connection` usa mutação
/// interna sem sincronização própria (`!Sync`), e `Store` precisa ser
/// `Send + Sync` para virar tipo opaco do FFI, cujos métodos são despachados
/// de forma assíncrona e podem correr em threads diferentes do pool do
/// `flutter_rust_bridge`. Acesso concorrente a uma única conexão SQLite sem
/// Banco de dados cifrado de um dispositivo: identidade local e contatos.
///
/// A conexão fica atrás de um `Mutex<Option<Connection>>` para permitir
/// fechar a conexão sob demanda no bloqueio / auto-lock do aplicativo (D13),
/// liberando caches descriptografados e chaves em RAM.
pub struct Store {
    conn: Mutex<Option<rusqlite::Connection>>,
    /// Quem quer saber de toda mudança em mensagem. Fica aqui, e não em cada
    /// chamador, para que nenhum caminho de escrita possa esquecer de avisar:
    /// a timeline do Dart deixou de reler a lista inteira justamente porque
    /// este é o único ponto que sabe que algo mudou.
    observer: RwLock<Option<MessageObserver>>,
}

/// O que aconteceu com uma mensagem. Só identificadores: o conteúdo o Dart
/// pede depois, por `Core::get_message`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageChangeKind {
    /// Linha nova na timeline.
    Added,
    /// Estado de entrega ou ligação com o arquivo mudou.
    Updated,
    /// A chave efêmera foi destruída (vencimento ou visualização única).
    KeyExpired,
    /// As reações da mensagem mudaram.
    ReactionsChanged,
    /// A linha foi removida da timeline (cancelamento de item na fila offline).
    Removed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageChange {
    pub contact_device_id: [u8; 16],
    pub message_id: i64,
    pub kind: MessageChangeKind,
}

/// Chamado depois de a escrita terminar e fora do lock da conexão, então pode
/// sem risco só enfileirar (é o que o `StreamSink` faz).
pub type MessageObserver = Arc<dyn Fn(MessageChange) + Send + Sync>;

impl Store {
    /// Abre (criando se necessário) o banco em `path`, cifrado com a chave
    /// derivada de `master_secret`.
    pub fn open(path: &Path, master_secret: &kdf::Key) -> Result<Self> {
        let conn = rusqlite::Connection::open(path).map_err(|_| Error::Store)?;

        let db_key = kdf::derive(kdf::context::DATABASE, master_secret.as_bytes());
        apply_key(&conn, &db_key)?;
        apply_pragmas(&conn)?;

        schema::migrate(&conn).map_err(|_| Error::Store)?;

        for &retired in &get_retired_suite_ids() {
            let _ = purge_retired_on_conn(&conn, retired);
        }

        Ok(Self {
            conn: Mutex::new(Some(conn)),
            observer: RwLock::new(None),
        })
    }

    /// Executa uma operação sobre a conexão ativa. Se o banco estiver trancado
    /// (`None`), devolve [`Error::Locked`].
    fn with_conn<T, F: FnOnce(&rusqlite::Connection) -> Result<T>>(&self, f: F) -> Result<T> {
        let guard = self.conn.lock().map_err(|_| Error::Store)?;
        let conn = guard.as_ref().ok_or(Error::Locked)?;
        f(conn)
    }

    /// Troca o observador de mudanças em mensagens.
    pub fn set_message_observer(&self, observer: MessageObserver) {
        if let Ok(mut slot) = self.observer.write() {
            *slot = Some(observer);
        }
    }

    /// Avisa o observador. Roda depois de a escrita ter terminado: uma falha
    /// aqui (banco trancado no meio, sem observador) só perde o aviso, nunca
    /// desfaz a escrita, e a próxima leitura da linha traz o estado certo.
    fn announce(&self, kind: MessageChangeKind, ids: &[i64]) {
        if ids.is_empty() {
            return;
        }
        let Some(observer) = self.observer.read().ok().and_then(|slot| slot.clone()) else {
            return;
        };
        let Ok(owners) = self.with_conn(|conn| messages::contacts_of(conn, ids)) else {
            return;
        };
        for (message_id, contact_device_id) in owners {
            observer(MessageChange {
                contact_device_id,
                message_id,
                kind,
            });
        }
    }

    /// Como [`Self::announce`] para a mensagem de saída ligada a `file_id`.
    fn announce_by_file_id(&self, file_id: &[u8; 16], contact_device_id: &[u8; 16]) {
        if let Ok(Some(id)) = self.outgoing_message_id_by_file_id(file_id, contact_device_id) {
            self.announce(MessageChangeKind::Updated, &[id]);
        }
    }

    /// Quando a próxima chave efêmera vence (segundos Unix), se houver alguma.
    pub fn next_ephemeral_expiry(&self) -> Result<Option<i64>> {
        self.with_conn(messages::next_ephemeral_expiry)
    }

    /// Fecha a conexão com o banco cifrado, liberando da memória páginas
    /// em cache e contexto criptográfico do SQLCipher (D13 / F1).
    pub fn close(&self) -> Result<()> {
        let mut guard = self.conn.lock().map_err(|_| Error::Store)?;
        *guard = None;
        Ok(())
    }

    /// Reabre a conexão cifrada em `path` utilizando a chave mestre informada.
    pub fn reopen(&self, path: &Path, master_secret: &kdf::Key) -> Result<()> {
        let mut guard = self.conn.lock().map_err(|_| Error::Store)?;
        let conn = rusqlite::Connection::open(path).map_err(|_| Error::Store)?;
        let db_key = kdf::derive(kdf::context::DATABASE, master_secret.as_bytes());
        apply_key(&conn, &db_key)?;
        apply_pragmas(&conn)?;
        schema::migrate(&conn).map_err(|_| Error::Store)?;

        for &retired in &get_retired_suite_ids() {
            let _ = purge_retired_on_conn(&conn, retired);
        }

        *guard = Some(conn);
        Ok(())
    }

    /// Informa se o banco está trancado / fechado.
    pub fn is_closed(&self) -> Result<bool> {
        let guard = self.conn.lock().map_err(|_| Error::Store)?;
        Ok(guard.is_none())
    }

    /// Executa checkpoint do WAL para sincronizar o arquivo de banco principal.
    pub fn checkpoint(&self) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .map_err(|_| Error::Store)?;
            Ok(())
        })
    }

    /// Carrega a identidade local, criando uma na primeira execução.
    pub fn load_or_create_identity(&self) -> Result<LocalIdentity> {
        self.with_conn(identity::load_or_create)
    }

    /// Persiste um contato recém-pareado, opcionalmente com apelido.
    pub fn insert_contact(
        &self,
        contact: &PublicIdentity,
        paired_at_unix_secs: i64,
        nickname: Option<&str>,
    ) -> Result<()> {
        self.insert_contact_with_suite(contact, paired_at_unix_secs, nickname, 1)
    }

    /// Persiste um contato recém-pareado com uma suíte específica, opcionalmente com apelido.
    pub fn insert_contact_with_suite(
        &self,
        contact: &PublicIdentity,
        paired_at_unix_secs: i64,
        nickname: Option<&str>,
        suite_id: u8,
    ) -> Result<()> {
        self.with_conn(|conn| {
            contacts::insert_with_suite(conn, contact, paired_at_unix_secs, nickname, suite_id)
        })
    }

    /// Atualiza o apelido de um contato existente.
    pub fn update_contact_nickname(&self, device_id: &[u8; 16], nickname: &str) -> Result<()> {
        self.with_conn(|conn| contacts::update_nickname(conn, device_id, nickname))
    }

    /// Atualiza explicitamente as chaves criptográficas de um contato (reseta verificação e eleva suíte).
    pub fn update_contact_keys(&self, contact: &PublicIdentity, new_suite: u8) -> Result<()> {
        self.with_conn(|conn| contacts::update_keys(conn, contact, new_suite))
    }

    /// Descarta mensagens efêmeras, chaves efêmeras e transferências em staging cuja versão de cifra pertença
    /// a uma suíte criptográfica desativada (§10, D24).
    pub fn purge_retired_cipher_data(&self, retired_version: u8) -> Result<()> {
        self.with_conn(|conn| purge_retired_on_conn(conn, retired_version))
    }

    /// Lista todos os contatos pareados.
    pub fn list_contacts(&self) -> Result<Vec<contacts::StoredContact>> {
        self.with_conn(contacts::list)
    }

    /// Busca um contato pelo `device_id`.
    pub fn find_contact(&self, device_id: &[u8; 16]) -> Result<Option<contacts::StoredContact>> {
        self.with_conn(|conn| contacts::find_by_device_id(conn, device_id))
    }

    /// Consulta a suite_id gravada para o contato.
    pub fn get_contact_suite_id(&self, device_id: &[u8; 16]) -> Result<u8> {
        self.with_conn(|conn| contacts::get_suite_id(conn, device_id))
    }

    /// Atualiza a suite_id gravada para o contato.
    pub fn set_contact_suite_id(&self, device_id: &[u8; 16], suite_id: u8) -> Result<()> {
        self.with_conn(|conn| contacts::update_suite_id(conn, device_id, suite_id))
    }

    /// Define se o contato está verificado (Fase 9).
    pub fn set_verified(&self, device_id: &[u8; 16], verified: bool) -> Result<()> {
        self.with_conn(|conn| contacts::set_verified(conn, device_id, verified))
    }

    /// Define o status de verificação de um contato com safety number opcional.
    pub fn set_contact_verified(
        &self,
        device_id: &[u8; 16],
        is_verified: bool,
        verified_safety_number: Option<&str>,
    ) -> Result<()> {
        self.with_conn(|conn| {
            contacts::set_verified_with_sn(conn, device_id, is_verified, verified_safety_number)
        })
    }

    /// Consulta se um contato está verificado e o Safety Number salvo na verificação.
    pub fn get_contact_verified_status(
        &self,
        device_id: &[u8; 16],
    ) -> Result<(bool, Option<String>)> {
        self.with_conn(|conn| contacts::get_verified_status(conn, device_id))
    }

    /// Define uma configuração chave-valor do aplicativo (ex: apelido próprio).
    pub fn set_config(&self, key: &str, value: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO app_config (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                rusqlite::params![key, value],
            )
            .map_err(|_| Error::Store)?;
            Ok(())
        })
    }

    /// Obtém o valor de uma configuração do aplicativo.
    pub fn get_config(&self, key: &str) -> Result<Option<String>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT value FROM app_config WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| Error::Store)
        })
    }

    /// Define o TTL (em segundos) de mensagens efêmeras para o contato.
    pub fn set_ephemeral_ttl(&self, device_id: &[u8; 16], ttl_secs: i64) -> Result<()> {
        self.with_conn(|conn| contacts::set_ephemeral_ttl(conn, device_id, ttl_secs))
    }

    /// Consulta o TTL configurado para o contato.
    pub fn get_ephemeral_ttl(&self, device_id: &[u8; 16]) -> Result<i64> {
        self.with_conn(|conn| contacts::get_ephemeral_ttl(conn, device_id))
    }

    /// Substitui a identidade local no banco por uma restaurada.
    pub fn replace_identity(&self, identity: &LocalIdentity) -> Result<()> {
        self.with_conn(|conn| identity::replace_identity(conn, identity))
    }

    /// Remove todos os contatos do banco para restauração limpa.
    pub fn clear_contacts(&self) -> Result<()> {
        self.with_conn(contacts::clear)
    }

    /// Persiste uma mensagem de saída como `Pending`, antes de qualquer
    /// tentativa de envio.
    pub fn insert_pending_message(
        &self,
        contact_device_id: &[u8; 16],
        packet_type: PacketType,
        body: &str,
        created_at_unix_secs: i64,
    ) -> Result<i64> {
        let id = self.with_conn(|conn| {
            messages::insert_pending(
                conn,
                contact_device_id,
                packet_type,
                body,
                created_at_unix_secs,
            )
        })?;
        self.announce(MessageChangeKind::Added, &[id]);
        Ok(id)
    }

    /// Persiste uma mensagem recebida e já decifrada.
    pub fn insert_incoming_message(
        &self,
        contact_device_id: &[u8; 16],
        packet_type: PacketType,
        body: &str,
        received_at_unix_secs: i64,
    ) -> Result<i64> {
        let id = self.with_conn(|conn| {
            messages::insert_incoming(
                conn,
                contact_device_id,
                packet_type,
                body,
                received_at_unix_secs,
            )
        })?;
        // Idempotente por `global_id`: a repetição devolve a linha que já
        // existia e o aviso repetido é inofensivo, o Dart aplica por id.
        self.announce(MessageChangeKind::Added, &[id]);
        Ok(id)
    }

    /// Marca uma mensagem de saída como entregue ao transporte.
    pub fn mark_message_sent(&self, message_id: i64) -> Result<()> {
        if self.with_conn(|conn| messages::mark_sent(conn, message_id))? {
            self.announce(MessageChangeKind::Updated, &[message_id]);
        }
        Ok(())
    }

    /// Tira da fila de pendentes uma mensagem cujos bytes cifrados já saíram,
    /// informando se a linha de fato estava `Pending`.
    pub fn try_mark_message_sending(&self, message_id: i64) -> Result<bool> {
        let changed = self.with_conn(|conn| messages::mark_sending(conn, message_id))?;
        if changed {
            self.announce(MessageChangeKind::Updated, &[message_id]);
        }
        Ok(changed)
    }

    /// Tira da fila de pendentes uma mensagem cujos bytes cifrados já saíram.
    pub fn mark_message_sending(&self, message_id: i64) -> Result<()> {
        self.try_mark_message_sending(message_id).map(|_| ())
    }

    /// Devolve à fila uma mensagem `Sending` cujo envio não aconteceu.
    pub fn requeue_message(&self, message_id: i64) -> Result<()> {
        if self.with_conn(|conn| messages::requeue(conn, message_id))? {
            self.announce(MessageChangeKind::Updated, &[message_id]);
        }
        Ok(())
    }

    /// Marca como `Unknown` todo texto que ficou em `Sending` (abertura e trava).
    pub fn mark_sending_messages_unknown(&self) -> Result<usize> {
        let ids = self.with_conn(messages::mark_all_sending_unknown)?;
        self.announce(MessageChangeKind::Updated, &ids);
        Ok(ids.len())
    }

    /// Marca como `Unknown` os textos em `Sending` de um contato (§11.4).
    pub fn mark_sending_messages_unknown_for_contact(
        &self,
        contact_device_id: &[u8; 16],
    ) -> Result<usize> {
        let ids = self.with_conn(|conn| {
            messages::mark_sending_unknown_for_contact(conn, contact_device_id)
        })?;
        self.announce(MessageChangeKind::Updated, &ids);
        Ok(ids.len())
    }

    /// Devolve à fila um texto `Unknown`, a pedido da pessoa.
    pub fn resend_unknown_message(&self, message_id: i64) -> Result<()> {
        if self.with_conn(|conn| messages::resend_unknown(conn, message_id))? {
            self.announce(MessageChangeKind::Updated, &[message_id]);
        }
        Ok(())
    }

    /// Devolve à fila os envios em `Sending` de um único contato.
    pub fn requeue_sending_messages_for_contact(
        &self,
        contact_device_id: &[u8; 16],
    ) -> Result<usize> {
        let ids =
            self.with_conn(|conn| messages::requeue_sending_for_contact(conn, contact_device_id))?;
        self.announce(MessageChangeKind::Updated, &ids);
        Ok(ids.len())
    }

    /// `id` da mensagem de saída ligada a `file_id` deste contato.
    pub fn outgoing_message_id_by_file_id(
        &self,
        file_id: &[u8; 16],
        contact_device_id: &[u8; 16],
    ) -> Result<Option<i64>> {
        self.with_conn(|conn| messages::outgoing_id_by_file_id(conn, file_id, contact_device_id))
    }

    /// Devolve a `Pending` o envio de arquivo marcado como falha que vai retomar.
    pub fn reopen_failed_message_by_file_id(
        &self,
        file_id: &[u8; 16],
        contact_device_id: &[u8; 16],
    ) -> Result<bool> {
        let changed = self.with_conn(|conn| {
            messages::reopen_failed_by_file_id(conn, file_id, contact_device_id)
        })?;
        if changed {
            self.announce_by_file_id(file_id, contact_device_id);
        }
        Ok(changed)
    }

    /// Marca uma mensagem de saída `Pending` como falha.
    pub fn mark_message_failed(&self, message_id: i64) -> Result<()> {
        if self.with_conn(|conn| messages::mark_failed(conn, message_id))? {
            self.announce(MessageChangeKind::Updated, &[message_id]);
        }
        Ok(())
    }

    /// Liga a mensagem de um arquivo ao seu `file_id`.
    pub fn set_message_file_id(&self, message_id: i64, file_id: &[u8; 16]) -> Result<()> {
        self.with_conn(|conn| messages::set_file_id(conn, message_id, file_id))?;
        self.announce(MessageChangeKind::Updated, &[message_id]);
        Ok(())
    }

    /// Marca como recusada a mensagem de arquivo deste contato (`FILE_REJECT`).
    pub fn mark_message_rejected_by_file_id(
        &self,
        file_id: &[u8; 16],
        contact_device_id: &[u8; 16],
    ) -> Result<bool> {
        let changed = self.with_conn(|conn| {
            messages::mark_rejected_by_file_id(conn, file_id, contact_device_id)
        })?;
        if changed {
            self.announce_by_file_id(file_id, contact_device_id);
        }
        Ok(changed)
    }

    /// Marca como expirada a mensagem de arquivo deste contato (oferta sem resposta).
    pub fn mark_message_expired_by_file_id(
        &self,
        file_id: &[u8; 16],
        contact_device_id: &[u8; 16],
    ) -> Result<bool> {
        let changed = self.with_conn(|conn| {
            messages::mark_expired_by_file_id(conn, file_id, contact_device_id)
        })?;
        if changed {
            self.announce_by_file_id(file_id, contact_device_id);
        }
        Ok(changed)
    }

    /// Marca como falha a mensagem de arquivo deste contato (envio que não retoma mais).
    pub fn mark_message_failed_by_file_id(
        &self,
        file_id: &[u8; 16],
        contact_device_id: &[u8; 16],
    ) -> Result<bool> {
        let changed = self
            .with_conn(|conn| messages::mark_failed_by_file_id(conn, file_id, contact_device_id))?;
        if changed {
            self.announce_by_file_id(file_id, contact_device_id);
        }
        Ok(changed)
    }

    /// Marca como falha a nota de voz recebida deste contato cujo recebimento
    /// foi cancelado aqui.
    pub fn mark_received_message_failed_by_file_id(
        &self,
        file_id: &[u8; 16],
        contact_device_id: &[u8; 16],
    ) -> Result<bool> {
        let ids = self.with_conn(|conn| {
            messages::mark_received_failed_by_file_id(conn, file_id, contact_device_id)
        })?;
        self.announce(MessageChangeKind::Updated, &ids);
        Ok(!ids.is_empty())
    }

    /// Marca como falha os envios de arquivo/voz `Pending` que não podem retomar.
    pub fn fail_pending_transfers(&self) -> Result<usize> {
        let ids = self.with_conn(messages::fail_pending_transfers)?;
        self.announce(MessageChangeKind::Updated, &ids);
        Ok(ids.len())
    }

    /// Marca uma mensagem de saída como confirmada pelo par (via MSG_RECEIPT).
    pub fn mark_message_delivered(&self, message_id: i64) -> Result<()> {
        if self.with_conn(|conn| messages::mark_delivered(conn, message_id))? {
            self.announce(MessageChangeKind::Updated, &[message_id]);
        }
        Ok(())
    }

    /// Marca uma mensagem como entregue buscando por identificador global, id numérico ou ratchet_counter.
    pub fn mark_delivered_by_target(
        &self,
        target_id_str: &str,
        contact_device_id: &[u8; 16],
    ) -> Result<Option<i64>> {
        let id = self.with_conn(|conn| {
            messages::mark_delivered_by_target(conn, target_id_str, contact_device_id)
        })?;
        if let Some(id) = id {
            self.announce(MessageChangeKind::Updated, &[id]);
        }
        Ok(id)
    }

    /// Atualiza o ratchet_counter associado a uma mensagem enviada.
    pub fn update_message_ratchet_counter(&self, message_id: i64, counter: i64) -> Result<()> {
        self.with_conn(|conn| messages::update_ratchet_counter(conn, message_id, counter))
    }

    /// Obtém o identificador global (UUID) de uma mensagem pelo seu rowid local.
    pub fn get_message_global_id(&self, message_id: i64) -> Result<Option<String>> {
        self.with_conn(|conn| messages::get_message_global_id(conn, message_id))
    }

    /// Marca mensagem efêmera como lida, disparando o temporizador regressivo.
    pub fn mark_message_read(&self, message_id: i64, unix_now: i64) -> Result<()> {
        if self.with_conn(|conn| messages::mark_message_read(conn, message_id, unix_now))? {
            self.announce(MessageChangeKind::KeyExpired, &[message_id]);
        }
        Ok(())
    }

    /// Varre e destrói chaves de mensagens efêmeras vencidas.
    pub fn sweep_expired_ephemeral_messages(&self, unix_now: i64) -> Result<usize> {
        let expired =
            self.with_conn(|conn| messages::sweep_expired_ephemeral_messages(conn, unix_now))?;
        self.announce(MessageChangeKind::KeyExpired, &expired);
        Ok(expired.len())
    }

    /// Uma mensagem pelo `id`; `None` se sumiu ou se a lista a esconde.
    pub fn get_message(&self, message_id: i64) -> Result<Option<messages::StoredMessage>> {
        self.with_conn(|conn| messages::get_by_id(conn, message_id))
    }

    /// Mensagens de um contato com paginação opcional (`since_id`, `limit`).
    pub fn list_messages_paginated(
        &self,
        contact_device_id: &[u8; 16],
        since_id: Option<i64>,
        limit: Option<usize>,
    ) -> Result<Vec<messages::StoredMessage>> {
        self.with_conn(|conn| {
            messages::list_for_contact_paginated(conn, contact_device_id, since_id, limit)
        })
    }

    /// Todas as mensagens de um contato, mais antigas primeiro.
    pub fn list_messages(
        &self,
        contact_device_id: &[u8; 16],
    ) -> Result<Vec<messages::StoredMessage>> {
        self.list_messages_paginated(contact_device_id, None, None)
    }

    /// Mensagens de saída ainda não entregues.
    pub fn list_pending_messages(
        &self,
        contact_device_id: &[u8; 16],
    ) -> Result<Vec<messages::StoredMessage>> {
        self.with_conn(|conn| messages::list_pending(conn, contact_device_id))
    }

    /// A mensagem de texto `Pending` mais antiga do contato.
    pub fn next_pending_message(
        &self,
        contact_device_id: &[u8; 16],
    ) -> Result<Option<messages::StoredMessage>> {
        self.with_conn(|conn| messages::next_pending(conn, contact_device_id))
    }

    /// Só para teste: faz `mark_sending` falhar com `Error::Store` via trigger temporário.
    #[cfg(any(test, feature = "testing"))]
    pub fn set_fail_mark_sending_for_test(&self, fail: bool) -> Result<()> {
        let sql = if fail {
            format!(
                "CREATE TEMP TRIGGER IF NOT EXISTS fail_mark_sending
                 BEFORE UPDATE ON messages
                 WHEN NEW.delivery_state = {}
                 BEGIN
                     SELECT RAISE(ABORT, 'injected mark_sending failure');
                 END;",
                messages::DeliveryState::Sending as i64
            )
        } else {
            "DROP TRIGGER IF EXISTS fail_mark_sending;".to_string()
        };
        self.with_conn(|conn| conn.execute_batch(&sql).map_err(|_| Error::Store))
    }

    /// Adiciona uma reação emoji a uma mensagem.
    pub fn add_reaction(
        &self,
        message_id: i64,
        contact_device_id: &[u8; 16],
        emoji: &str,
        created_at_unix_secs: i64,
    ) -> Result<()> {
        self.with_conn(|conn| {
            messages::add_reaction(
                conn,
                message_id,
                contact_device_id,
                emoji,
                created_at_unix_secs,
            )
        })?;
        self.announce(MessageChangeKind::ReactionsChanged, &[message_id]);
        Ok(())
    }

    /// Adiciona uma reação emoji a uma mensagem buscando pelo identificador global ou rowid local.
    pub fn add_reaction_by_target(
        &self,
        target_id_str: &str,
        contact_device_id: &[u8; 16],
        emoji: &str,
        created_at_unix_secs: i64,
    ) -> Result<Option<i64>> {
        let id = self.with_conn(|conn| {
            messages::add_reaction_by_target(
                conn,
                target_id_str,
                contact_device_id,
                emoji,
                created_at_unix_secs,
            )
        })?;
        if let Some(id) = id {
            self.announce(MessageChangeKind::ReactionsChanged, &[id]);
        }
        Ok(id)
    }

    /// Consulta as reações emoji vinculadas a uma mensagem.
    pub fn get_reactions(&self, message_id: i64) -> Result<Vec<String>> {
        self.with_conn(|conn| messages::get_reactions_for_message(conn, message_id))
    }

    /// Persiste `transfer_secret` (D15) e o manifesto de uma transferência nova.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_file_transfer(
        &self,
        file_id: &[u8; 16],
        direction: transfers::Direction,
        contact_device_id: &[u8; 16],
        manifest_cbor: &[u8],
        transfer_secret: &[u8],
        created_at_unix_secs: i64,
        kind: crate::file::transfer::TransferKind,
        offered: bool,
    ) -> Result<()> {
        self.with_conn(|conn| {
            transfers::insert(
                conn,
                file_id,
                direction,
                contact_device_id,
                manifest_cbor,
                transfer_secret,
                created_at_unix_secs,
                kind,
                offered,
            )
        })?;
        // A linha em `messages` já foi anunciada antes desta inserção; quando o
        // item entra na fila offline, `can_cancel_queued` passa a valer aqui.
        if direction == transfers::Direction::Sending && !offered {
            self.announce_by_file_id(file_id, contact_device_id);
        }
        Ok(())
    }

    /// Cancela um item na fila offline, apagando `file_transfers` e a mensagem
    /// `Pending` numa transação única se `is_idle` confirmar ausência de handle
    /// ativo. Anuncia [`MessageChangeKind::Removed`] fora da trava do banco.
    pub fn cancel_queued_transfer_if<F>(
        &self,
        message_id: i64,
        is_idle: F,
    ) -> Result<Option<[u8; 16]>>
    where
        F: FnOnce(&[u8; 16]) -> bool,
    {
        let cancelled =
            self.with_conn(|conn| messages::cancel_queued_transfer_if(conn, message_id, is_idle))?;
        if let Some((file_id, contact_device_id)) = cancelled {
            if let Some(observer) = self.observer.read().ok().and_then(|slot| slot.clone()) {
                observer(MessageChange {
                    contact_device_id,
                    message_id,
                    kind: MessageChangeKind::Removed,
                });
            }
            return Ok(Some(file_id));
        }
        Ok(None)
    }

    /// Busca uma transferência persistida pelo `file_id`.
    pub fn find_file_transfer(
        &self,
        file_id: &[u8; 16],
    ) -> Result<Option<transfers::StoredTransfer>> {
        self.with_conn(|conn| transfers::find(conn, file_id))
    }

    /// Transferências que passaram do teto de retenção ou da oferta sem resposta.
    pub fn list_due_file_transfers(
        &self,
        retention_cutoff: i64,
        offer_cutoff: i64,
    ) -> Result<Vec<transfers::DueTransfer>> {
        self.with_conn(|conn| transfers::list_due(conn, retention_cutoff, offer_cutoff))
    }

    /// A transferência ainda tem linha em `file_transfers`.
    pub fn file_transfer_exists(&self, file_id: &[u8; 16]) -> Result<bool> {
        self.with_conn(|conn| transfers::exists(conn, file_id))
    }

    /// Registra que a oferta da transferência foi respondida (§7.7 item 5).
    pub fn mark_file_transfer_answered(&self, file_id: &[u8; 16]) -> Result<()> {
        self.with_conn(|conn| transfers::mark_answered(conn, file_id))
    }

    /// Registra que a oferta (`FILE_METADATA`) da transferência foi selada.
    pub fn mark_file_transfer_offered(&self, file_id: &[u8; 16]) -> Result<()> {
        if let Some(contact_device_id) =
            self.with_conn(|conn| transfers::mark_offered(conn, file_id))?
        {
            self.announce_by_file_id(file_id, &contact_device_id);
        }
        Ok(())
    }

    /// Quantos envios ao contato ainda esperam resposta (a fila offline, D30).
    pub fn count_unanswered_sending_transfers(
        &self,
        contact_device_id: &[u8; 16],
    ) -> Result<usize> {
        self.with_conn(|conn| transfers::count_unanswered_sending(conn, contact_device_id))
    }

    /// Transferências de um contato numa direção.
    pub fn list_file_transfers_for_contact(
        &self,
        contact_device_id: &[u8; 16],
        direction: transfers::Direction,
    ) -> Result<Vec<transfers::StoredTransfer>> {
        self.with_conn(|conn| transfers::list_for_contact(conn, contact_device_id, direction))
    }

    /// Todo `file_id` com transferência persistida.
    pub fn list_active_file_transfer_ids(&self) -> Result<Vec<[u8; 16]>> {
        self.with_conn(transfers::list_active_file_ids)
    }

    /// Remove o registro ao completar ou abortar.
    pub fn delete_file_transfer(&self, file_id: &[u8; 16]) -> Result<()> {
        self.with_conn(|conn| transfers::delete(conn, file_id))
    }

    /// Apaga o registro deixando a lápide que repete `notice` ao par (§7.8).
    pub fn retire_file_transfer(
        &self,
        file_id: &[u8; 16],
        notice: transfers::EndNotice,
        retention_secs: i64,
    ) -> Result<()> {
        self.with_conn(|conn| transfers::retire(conn, file_id, notice, retention_secs))
    }

    /// A lápide de `file_id`, se ainda não venceu em `now`.
    pub fn find_transfer_tombstone(
        &self,
        file_id: &[u8; 16],
        now: i64,
    ) -> Result<Option<transfers::Tombstone>> {
        self.with_conn(|conn| transfers::find_tombstone(conn, file_id, now))
    }

    /// Apaga as lápides vencidas em `now`.
    pub fn delete_expired_transfer_tombstones(&self, now: i64) -> Result<()> {
        self.with_conn(|conn| transfers::delete_expired_tombstones(conn, now))
    }
}

impl core::fmt::Debug for Store {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Store(<opaco>)")
    }
}

fn get_retired_suite_ids() -> Vec<u8> {
    #[allow(unused_mut)]
    let mut retired = crate::crypto::Suite::RETIRED.to_vec();
    #[cfg(any(test, feature = "testing"))]
    {
        for id in [1u8, 2u8] {
            if crate::crypto::Suite::is_retired(id) && !retired.contains(&id) {
                retired.push(id);
            }
        }
    }
    retired
}

fn purge_retired_on_conn(conn: &rusqlite::Connection, retired_version: u8) -> Result<()> {
    conn.execute(
        "DELETE FROM ephemeral_message_keys WHERE message_id IN (
            SELECT id FROM messages WHERE is_ephemeral = 1 AND body_cipher_version = ?1
         )",
        rusqlite::params![retired_version as i64],
    )
    .map_err(|_| Error::Store)?;

    conn.execute(
        "DELETE FROM messages WHERE is_ephemeral = 1 AND body_cipher_version = ?1",
        rusqlite::params![retired_version as i64],
    )
    .map_err(|_| Error::Store)?;

    conn.execute(
        "DELETE FROM file_transfers WHERE staging_cipher_version = ?1",
        rusqlite::params![retired_version as i64],
    )
    .map_err(|_| Error::Store)?;

    Ok(())
}

/// Aplica `PRAGMA key` na conexão. Isolado em função própria porque a chave
/// precisa ser formatada como blob hexadecimal (`x'...'`) para o SQLCipher não
/// tentar interpretar bytes arbitrários como texto.
fn apply_key(conn: &rusqlite::Connection, key: &kdf::Key) -> Result<()> {
    // Cada passo intermediário carrega a chave em hexadecimal, então todos
    // são `Zeroizing`. O `String` interno que o rusqlite monta ao aplicar o
    // pragma escapa ao nosso controle. `write!` evita o `String` temporário de `format!` por byte.
    use std::fmt::Write;
    let mut pragma = Zeroizing::new(String::with_capacity(4 + 2 * key.as_bytes().len()));
    pragma.push_str("x'");
    for b in key.as_bytes() {
        write!(pragma, "{b:02x}").map_err(|_| Error::Store)?;
    }
    pragma.push('\'');
    conn.pragma_update(None, "key", pragma.as_str())
        .map_err(|_| Error::Store)
}

/// Configura os pragmas obrigatórios da conexão:
/// - `cipher_compatibility = 4`: fixa os parâmetros de criptografia no padrão do SQLCipher 4
///   (PBKDF2-HMAC-SHA512, 256.000 iterações, páginas de 4096 B, HMAC-SHA512), garantindo que futuras
///   atualizações de versão do SQLCipher não alterem os padrões nem quebrem a leitura de bancos existentes (#40).
/// - `journal_mode = WAL`: concorrência e flush determinístico via checkpoint (D13).
/// - `secure_delete = ON`: sobrescreve com zeros as páginas/células liberadas por DELETE,
///   impedindo que chaves efêmeras destruídas continuem legíveis nas páginas livres (S-14).
fn apply_pragmas(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA cipher_compatibility = 4;
         PRAGMA journal_mode = WAL;
         PRAGMA secure_delete = ON;",
    )
    .map_err(|_| Error::Store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::identity::LocalIdentity;

    fn temp_db_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
        dir.path().join("viska.sqlite3")
    }

    fn key(seed: u8) -> kdf::Key {
        kdf::Key::from_bytes([seed; 32])
    }

    #[test]
    fn write_and_read_contact_returns_identical_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let k = key(1);

        let contact = LocalIdentity::generate().unwrap().public();
        {
            let store = Store::open(&path, &k).unwrap();
            store
                .insert_contact(&contact, 1_700_000_000, Some("Alice"))
                .unwrap();
        }

        let store = Store::open(&path, &k).unwrap();
        let (found, paired_at, nickname, is_verified) =
            store.find_contact(&contact.device_id).unwrap().unwrap();
        assert_eq!(found, contact);
        assert_eq!(paired_at, 1_700_000_000);
        assert_eq!(nickname.as_deref(), Some("Alice"));
        assert!(!is_verified);
    }

    #[test]
    fn open_with_wrong_key_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);

        {
            let store = Store::open(&path, &key(1)).unwrap();
            store.load_or_create_identity().unwrap();
        }

        assert!(matches!(Store::open(&path, &key(2)), Err(Error::Store)));
    }

    #[test]
    fn identity_survives_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let k = key(3);

        let first = {
            let store = Store::open(&path, &k).unwrap();
            store.load_or_create_identity().unwrap()
        };

        let second = {
            let store = Store::open(&path, &k).unwrap();
            store.load_or_create_identity().unwrap()
        };

        assert_eq!(first.public(), second.public());
    }

    #[test]
    fn nonexistent_contact_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let store = Store::open(&path, &key(4)).unwrap();

        assert!(store.find_contact(&[0u8; 16]).unwrap().is_none());
    }

    #[test]
    fn list_contacts_returns_all_paired_contacts() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let store = Store::open(&path, &key(5)).unwrap();

        let a = LocalIdentity::generate().unwrap().public();
        let b = LocalIdentity::generate().unwrap().public();
        store.insert_contact(&a, 1, None).unwrap();
        store.insert_contact(&b, 2, Some("Bob")).unwrap();

        let listed = store.list_contacts().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|(c, _, _, _)| c == &a));
        assert!(listed
            .iter()
            .any(|(c, _, nick, _)| c == &b && nick.as_deref() == Some("Bob")));
    }

    #[test]
    fn locking_closes_db_and_reopening_restores_access() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let k = key(6);

        let store = Store::open(&path, &k).unwrap();
        let id = store.load_or_create_identity().unwrap();
        assert!(!store.is_closed().unwrap());

        // Fecha / tranca o banco
        store.close().unwrap();
        assert!(store.is_closed().unwrap());

        // Operação sobre banco trancado falha com Error::Locked
        assert!(matches!(
            store.load_or_create_identity(),
            Err(Error::Locked)
        ));

        // Reabre com a chave mestre
        store.reopen(&path, &k).unwrap();
        assert!(!store.is_closed().unwrap());
        let reaberta = store.load_or_create_identity().unwrap();
        assert_eq!(id.public(), reaberta.public());
    }

    #[test]
    fn ephemeral_ttl_configuration_persists_and_retrieves() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let k = key(7);

        let store = Store::open(&path, &k).unwrap();
        let contact = LocalIdentity::generate().unwrap().public();
        store.insert_contact(&contact, 100, None).unwrap();

        assert_eq!(store.get_ephemeral_ttl(&contact.device_id).unwrap(), 0);

        store.set_ephemeral_ttl(&contact.device_id, 3600).unwrap();
        assert_eq!(store.get_ephemeral_ttl(&contact.device_id).unwrap(), 3600);
    }

    #[test]
    fn contact_nickname_update_and_general_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let k = key(8);

        let store = Store::open(&path, &k).unwrap();
        let contact = LocalIdentity::generate().unwrap().public();
        store.insert_contact(&contact, 100, None).unwrap();

        // Inicialmente sem apelido
        let (_, _, nick, _) = store.find_contact(&contact.device_id).unwrap().unwrap();
        assert!(nick.is_none());

        // Atualiza apelido do contato
        store
            .update_contact_nickname(&contact.device_id, "Meu Amigo")
            .unwrap();
        let (_, _, nick, _) = store.find_contact(&contact.device_id).unwrap().unwrap();
        assert_eq!(nick.as_deref(), Some("Meu Amigo"));

        // Re-inserção com None preserva o apelido existente
        store.insert_contact(&contact, 200, None).unwrap();
        let (_, _, nick, _) = store.find_contact(&contact.device_id).unwrap().unwrap();
        assert_eq!(nick.as_deref(), Some("Meu Amigo"));

        // Verificação de contato
        store
            .set_contact_verified(&contact.device_id, true, Some("12345 67890"))
            .unwrap();
        let (verified, sn) = store
            .get_contact_verified_status(&contact.device_id)
            .unwrap();
        assert!(verified);
        assert_eq!(sn.as_deref(), Some("12345 67890"));

        let (_, _, _, is_v) = store.find_contact(&contact.device_id).unwrap().unwrap();
        assert!(is_v);

        // Configurações do app (ex: apelido próprio)
        assert_eq!(store.get_config("my_nickname").unwrap(), None);
        store.set_config("my_nickname", "Luis").unwrap();
        assert_eq!(
            store.get_config("my_nickname").unwrap().as_deref(),
            Some("Luis")
        );
        store.set_config("my_nickname", "Luis H.").unwrap();
        assert_eq!(
            store.get_config("my_nickname").unwrap().as_deref(),
            Some("Luis H.")
        );
    }

    #[test]
    fn ephemeral_key_shredded_and_not_in_decrypted_db_or_wal() {
        use crate::wire::packet_type::PacketType;

        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let k = key(42);

        let contact = LocalIdentity::generate().unwrap().public();
        let (k_msg, _msg_id) = {
            let store = Store::open(&path, &k).unwrap();
            let sd: i64 = store
                .with_conn(|conn| {
                    conn.query_row("PRAGMA secure_delete;", [], |r| r.get(0))
                        .map_err(|_| Error::Store)
                })
                .unwrap();
            assert_eq!(sd, 1, "PRAGMA secure_delete deve estar ativado (1)");

            store.insert_contact(&contact, 1_000, None).unwrap();
            store.set_ephemeral_ttl(&contact.device_id, 60).unwrap();

            let msg_id = store
                .insert_incoming_message(
                    &contact.device_id,
                    PacketType::MsgText,
                    "segredo efêmero",
                    1000,
                )
                .unwrap();

            let k_msg: Vec<u8> = store
                .with_conn(|conn| {
                    conn.query_row(
                        "SELECT key FROM ephemeral_message_keys WHERE message_id = ?1",
                        [msg_id],
                        |r| r.get(0),
                    )
                    .map_err(|_| Error::Store)
                })
                .unwrap();
            assert_eq!(k_msg.len(), 32);

            store.mark_message_read(msg_id, 1010).unwrap();
            let swept = store.sweep_expired_ephemeral_messages(1071).unwrap();
            assert_eq!(swept, 1);

            store.close().unwrap();
            (k_msg, msg_id)
        };

        // Decifra o banco usando sqlcipher_export para validar o conteúdo exportado em claro.
        let plaintext_path = dir.path().join("plaintext.sqlite3");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let db_key = kdf::derive(kdf::context::DATABASE, k.as_bytes());
            apply_key(&conn, &db_key).unwrap();
            conn.execute_batch(&format!(
                "ATTACH DATABASE '{}' AS plaintext KEY '';
                 SELECT sqlcipher_export('plaintext');
                 DETACH DATABASE plaintext;",
                plaintext_path.to_str().unwrap()
            ))
            .unwrap();
        }

        // Lê todo o conteúdo das páginas do banco decifrado.
        let decrypted_db_bytes = std::fs::read(&plaintext_path).unwrap();
        assert!(
            !decrypted_db_bytes
                .windows(k_msg.len())
                .any(|w| w == k_msg.as_slice()),
            "K_msg ainda encontrada nas páginas livres do banco decifrado!"
        );

        // Verifica o arquivo WAL: se existir, deve estar vazio ou não conter K_msg.
        let wal_path = dir.path().join("viska.sqlite3-wal");
        if wal_path.exists() {
            let wal_bytes = std::fs::read(&wal_path).unwrap();
            assert!(
                !wal_bytes
                    .windows(k_msg.len())
                    .any(|w| w == k_msg.as_slice()),
                "K_msg ainda encontrada no WAL!"
            );
            assert_eq!(wal_bytes.len(), 0, "WAL deve estar truncado após sweep");
        }
    }

    #[test]
    fn database_created_without_cipher_compatibility_reopens_with_pragma() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let k = key(42);
        let contact = LocalIdentity::generate().unwrap().public();

        // 1. Cria o banco manualmente sem o pragma cipher_compatibility (como bancos legados)
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let db_key = kdf::derive(kdf::context::DATABASE, k.as_bytes());
            apply_key(&conn, &db_key).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA secure_delete = ON;",
            )
            .unwrap();
            schema::migrate(&conn).unwrap();
            contacts::insert(&conn, &contact, 1_700_000_000, Some("LegacyAlice")).unwrap();
        }

        // 2. Reabre pelo Store::open (que agora aplica PRAGMA cipher_compatibility = 4)
        let store = Store::open(&path, &k).unwrap();
        let (found, paired_at, nickname, _) =
            store.find_contact(&contact.device_id).unwrap().unwrap();
        assert_eq!(found, contact);
        assert_eq!(paired_at, 1_700_000_000);
        assert_eq!(nickname.as_deref(), Some("LegacyAlice"));
    }

    #[test]
    fn sqlcipher_export_matches_before_and_after_reopening_with_pragma() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let k = key(43);
        let contact = LocalIdentity::generate().unwrap().public();

        // 1. Cria o banco sem cipher_compatibility e exporta antes da reabertura
        let export_before_path = dir.path().join("export_before.sqlite3");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let db_key = kdf::derive(kdf::context::DATABASE, k.as_bytes());
            apply_key(&conn, &db_key).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA secure_delete = ON;",
            )
            .unwrap();
            schema::migrate(&conn).unwrap();
            contacts::insert(&conn, &contact, 1_700_000_000, Some("ExportTest")).unwrap();

            conn.execute_batch(&format!(
                "ATTACH DATABASE '{}' AS plaintext_before KEY '';
                 SELECT sqlcipher_export('plaintext_before');
                 DETACH DATABASE plaintext_before;",
                export_before_path.to_str().unwrap()
            ))
            .unwrap();
        }

        // 2. Reabre com Store::open (com PRAGMA cipher_compatibility = 4) e exporta novamente
        let export_after_path = dir.path().join("export_after.sqlite3");
        {
            let store = Store::open(&path, &k).unwrap();
            store
                .with_conn(|conn| {
                    conn.execute_batch(&format!(
                        "ATTACH DATABASE '{}' AS plaintext_after KEY '';
                         SELECT sqlcipher_export('plaintext_after');
                         DETACH DATABASE plaintext_after;",
                        export_after_path.to_str().unwrap()
                    ))
                    .map_err(|_| Error::Store)?;
                    Ok(())
                })
                .unwrap();
        }

        // 3. Afirma que ambos os bancos exportados têm o mesmo conteúdo e esquema
        let conn_before = rusqlite::Connection::open(&export_before_path).unwrap();
        let conn_after = rusqlite::Connection::open(&export_after_path).unwrap();

        let count_before: i64 = conn_before
            .query_row("SELECT count(*) FROM contacts", [], |row| row.get(0))
            .unwrap();
        let count_after: i64 = conn_after
            .query_row("SELECT count(*) FROM contacts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count_before, count_after);

        let nick_before: String = conn_before
            .query_row("SELECT nickname FROM contacts LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        let nick_after: String = conn_after
            .query_row("SELECT nickname FROM contacts LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(nick_before, nick_after);
        assert_eq!(nick_before, "ExportTest");
    }

    #[test]
    fn legacy_db_schema_v8_migrates_to_v9_and_keeps_all_data_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_db_path(&dir);
        let k = key(44);

        let contact = LocalIdentity::generate().unwrap().public();
        let file_id = [42u8; 16];

        // 1. Cria o banco e roda as primeiras 8 migrations
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let db_key = kdf::derive(kdf::context::DATABASE, k.as_bytes());
            apply_key(&conn, &db_key).unwrap();
            apply_pragmas(&conn).unwrap();
            for migration in &schema::MIGRATIONS[..8] {
                conn.execute_batch(migration).unwrap();
            }
            conn.pragma_update(None, "user_version", 8).unwrap();

            // Insere contato
            conn.execute(
                "INSERT INTO contacts (device_id, signing_pubkey, dh_pubkey, paired_at, nickname)
                 VALUES (?1, ?2, ?3, 1000, 'Legacy')",
                rusqlite::params![
                    contact.device_id.as_slice(),
                    contact.signing.as_slice(),
                    contact.dh.as_bytes().as_slice()
                ],
            )
            .unwrap();

            // Insere mensagem
            conn.execute(
                "INSERT INTO messages (id, contact_device_id, direction, packet_type, body, delivery_state, ratchet_counter, created_at_unix_secs, global_id)
                 VALUES (1, ?1, 1, 16, 'conteudo legado', 2, 0, 2000, 'legacy-uuid')",
                rusqlite::params![contact.device_id.as_slice()],
            ).unwrap();

            // Insere file transfer
            conn.execute(
                "INSERT INTO file_transfers (file_id, direction, contact_device_id, manifest_cbor, transfer_secret, created_at_unix_secs, kind)
                 VALUES (?1, 1, ?2, ?3, ?4, 3000, 0)",
                rusqlite::params![file_id.as_slice(), contact.device_id.as_slice(), [8u8; 32].as_slice(), [7u8; 32].as_slice()],
            ).unwrap();
        }

        // 2. Abre usando Store::open, que executa schema::migrate
        let store = Store::open(&path, &k).unwrap();

        // 3. Verifica se o contato continua legível e tem suite_id = 1
        let found_contact = store.find_contact(&contact.device_id).unwrap().unwrap();
        assert_eq!(found_contact.0, contact);
        assert_eq!(found_contact.2.as_deref(), Some("Legacy"));
        assert_eq!(store.get_contact_suite_id(&contact.device_id).unwrap(), 1);

        // 4. Verifica se a mensagem continua legível
        let msgs = store.list_messages(&contact.device_id).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].body, "conteudo legado");
        assert_eq!(msgs[0].global_id.as_deref(), Some("legacy-uuid"));

        // 5. Verifica se o file transfer continua legível
        let transfer = store.find_file_transfer(&file_id).unwrap().unwrap();
        assert_eq!(transfer.file_id, file_id);
        assert_eq!(transfer.created_at_unix_secs, 3000);
    }

    #[test]
    fn purge_retired_suite_clears_messages_and_file_transfers_with_retired_cipher_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let store = Store::open(&path, &key(99)).unwrap();

        let peer = LocalIdentity::generate().unwrap().public();
        store.insert_contact(&peer, 1000, Some("Peer")).unwrap();

        // Insere mensagem efêmera com body_cipher_version = 1
        // Insere mensagem efêmera com body_cipher_version = 1 e chave efêmera associada
        store.with_conn(|conn| {
            conn.execute(
                "INSERT INTO messages (id, contact_device_id, direction, packet_type, body, delivery_state, created_at_unix_secs, is_ephemeral, body_cipher_version)
                 VALUES (10, ?1, 0, 0x10, 'efemera na suite 1', 0, 1000, 1, 1)",
                rusqlite::params![peer.device_id.as_slice()],
            ).unwrap();

            conn.execute(
                "INSERT INTO ephemeral_message_keys (message_id, key, read_at, expires_at)
                 VALUES (10, ?1, NULL, 5000)",
                rusqlite::params![[0xeeu8; 32].as_slice()],
            ).unwrap();

            // Insere transferência em staging com staging_cipher_version = 1
            conn.execute(
                "INSERT INTO file_transfers (file_id, direction, contact_device_id, manifest_cbor, transfer_secret, created_at_unix_secs, kind, staging_cipher_version)
                 VALUES (?1, 1, ?2, X'00', ?3, 1000, 0, 1)",
                rusqlite::params![[0xaau8; 16].as_slice(), peer.device_id.as_slice(), [0xbbu8; 32].as_slice()],
            ).unwrap();

            Ok(())
        }).unwrap();

        // Afirma que antes do expurgo existem linhas na versão 1
        store
            .with_conn(|conn| {
                let m_count: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM messages WHERE body_cipher_version = 1",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let k_count: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM ephemeral_message_keys WHERE message_id = 10",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let f_count: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM file_transfers WHERE staging_cipher_version = 1",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(m_count, 1);
                assert_eq!(k_count, 1);
                assert_eq!(f_count, 1);
                Ok(())
            })
            .unwrap();

        // Executa o expurgo da suíte desativada 1 (Item 4)
        store.purge_retired_cipher_data(1).unwrap();

        // Afirma que nenhuma linha de messages, ephemeral_message_keys ou file_transfers fica com versão de cifra desativada
        store
            .with_conn(|conn| {
                let m_count: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM messages WHERE body_cipher_version = 1",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let k_count: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM ephemeral_message_keys WHERE message_id = 10",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let f_count: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM file_transfers WHERE staging_cipher_version = 1",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(
                    m_count, 0,
                    "nenhuma linha de messages deve permanecer na versao desativada"
                );
                assert_eq!(k_count, 0, "nenhuma chave efêmera deve permanecer");
                assert_eq!(
                    f_count, 0,
                    "nenhuma linha de file_transfers deve permanecer na versao desativada"
                );
                Ok(())
            })
            .unwrap();
    }

    mod message_changes {
        use super::*;
        use crate::wire::packet_type::PacketType;
        use std::sync::{Arc, Mutex};

        fn observed_store(
            dir: &tempfile::TempDir,
        ) -> (Store, [u8; 16], Arc<Mutex<Vec<MessageChange>>>) {
            let store = Store::open(&temp_db_path(dir), &key(3)).unwrap();
            let contact = LocalIdentity::generate().unwrap().public();
            store.insert_contact(&contact, 100, None).unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&seen);
            store.set_message_observer(Arc::new(move |c| sink.lock().unwrap().push(c)));
            (store, contact.device_id, seen)
        }

        fn kinds(seen: &Arc<Mutex<Vec<MessageChange>>>) -> Vec<MessageChangeKind> {
            seen.lock().unwrap().iter().map(|c| c.kind).collect()
        }

        #[test]
        fn announces_added_updated_and_reactions_with_owner() {
            let dir = tempfile::tempdir().unwrap();
            let (store, contact, seen) = observed_store(&dir);
            let id = store
                .insert_pending_message(&contact, PacketType::MsgText, "oi", 1000)
                .unwrap();
            store.mark_message_sending(id).unwrap();
            store.add_reaction(id, &contact, "👍", 1001).unwrap();

            assert_eq!(
                kinds(&seen),
                vec![
                    MessageChangeKind::Added,
                    MessageChangeKind::Updated,
                    MessageChangeKind::ReactionsChanged
                ]
            );
            assert!(seen
                .lock()
                .unwrap()
                .iter()
                .all(|c| c.message_id == id && c.contact_device_id == contact));
        }

        #[test]
        fn stays_silent_when_a_conditional_update_changes_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let (store, contact, seen) = observed_store(&dir);
            let id = store
                .insert_pending_message(&contact, PacketType::MsgText, "oi", 1000)
                .unwrap();
            store.mark_message_sent(id).unwrap();
            seen.lock().unwrap().clear();

            // Já está `Sent`: nem rebaixar a `Sending` nem devolver à fila muda a linha.
            store.mark_message_sending(id).unwrap();
            store.requeue_message(id).unwrap();
            store.mark_message_failed(id).unwrap();

            assert!(seen.lock().unwrap().is_empty());
        }

        #[test]
        fn bulk_updates_announce_one_event_per_row() {
            let dir = tempfile::tempdir().unwrap();
            let (store, contact, seen) = observed_store(&dir);
            let a = store
                .insert_pending_message(&contact, PacketType::MsgText, "a", 1000)
                .unwrap();
            let b = store
                .insert_pending_message(&contact, PacketType::MsgText, "b", 1001)
                .unwrap();
            let untouched = store
                .insert_pending_message(&contact, PacketType::MsgText, "c", 1002)
                .unwrap();
            store.mark_message_sending(a).unwrap();
            store.mark_message_sending(b).unwrap();
            seen.lock().unwrap().clear();

            assert_eq!(store.mark_sending_messages_unknown().unwrap(), 2);

            let mut ids: Vec<i64> = seen.lock().unwrap().iter().map(|c| c.message_id).collect();
            ids.sort_unstable();
            assert_eq!(ids, vec![a, b]);
            assert!(!ids.contains(&untouched));
        }

        #[test]
        fn sweep_announces_key_expired_for_each_swept_message() {
            let dir = tempfile::tempdir().unwrap();
            let (store, contact, seen) = observed_store(&dir);
            store.set_ephemeral_ttl(&contact, 60).unwrap();
            let id = store
                .insert_incoming_message(&contact, PacketType::MsgText, "segredo", 1000)
                .unwrap();
            seen.lock().unwrap().clear();

            assert_eq!(store.sweep_expired_ephemeral_messages(1000).unwrap(), 0);
            assert!(seen.lock().unwrap().is_empty());

            let ceiling = 1000 + 7 * 86400 + 1;
            assert_eq!(
                store
                    .next_ephemeral_expiry()
                    .unwrap()
                    .map(|at| at <= ceiling),
                Some(true)
            );
            assert_eq!(store.sweep_expired_ephemeral_messages(ceiling).unwrap(), 1);
            assert_eq!(kinds(&seen), vec![MessageChangeKind::KeyExpired]);
            assert_eq!(seen.lock().unwrap()[0].message_id, id);
            assert_eq!(store.next_ephemeral_expiry().unwrap(), None);
        }

        #[test]
        fn view_once_read_announces_key_expired() {
            let dir = tempfile::tempdir().unwrap();
            let (store, contact, seen) = observed_store(&dir);
            store.set_ephemeral_ttl(&contact, 60).unwrap();
            let body = r#"{"viewOnce":true,"text":"x"}"#;
            let id = store
                .insert_incoming_message(&contact, PacketType::MsgText, body, 1000)
                .unwrap();
            seen.lock().unwrap().clear();

            store.mark_message_read(id, 1010).unwrap();

            assert_eq!(kinds(&seen), vec![MessageChangeKind::KeyExpired]);
        }

        #[test]
        fn get_message_matches_the_list_row_and_misses_unknown_ids() {
            let dir = tempfile::tempdir().unwrap();
            let (store, contact, _seen) = observed_store(&dir);
            let id = store
                .insert_pending_message(&contact, PacketType::MsgText, "oi", 1000)
                .unwrap();
            store.add_reaction(id, &contact, "👍", 1001).unwrap();

            let listed = store.list_messages(&contact).unwrap();
            let fetched = store.get_message(id).unwrap().unwrap();
            assert_eq!(fetched.body, listed[0].body);
            assert_eq!(fetched.reactions, listed[0].reactions);
            assert_eq!(fetched.id, listed[0].id);
            assert!(store.get_message(id + 99).unwrap().is_none());
        }

        #[test]
        fn announcing_without_an_observer_is_silent() {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&temp_db_path(&dir), &key(4)).unwrap();
            let contact = LocalIdentity::generate().unwrap().public();
            store.insert_contact(&contact, 100, None).unwrap();
            store
                .insert_pending_message(&contact.device_id, PacketType::MsgText, "oi", 1000)
                .unwrap();
        }

        #[test]
        fn cancel_queued_transfer_announces_removed_with_owner() {
            let dir = tempfile::tempdir().unwrap();
            let (store, contact, seen) = observed_store(&dir);
            let file_id = [21u8; 16];
            let msg_id = store
                .insert_pending_message(&contact, PacketType::FileMetadata, "doc.pdf", 1000)
                .unwrap();
            store.set_message_file_id(msg_id, &file_id).unwrap();
            store
                .insert_file_transfer(
                    &file_id,
                    transfers::Direction::Sending,
                    &contact,
                    b"m",
                    b"s",
                    1000,
                    crate::file::transfer::TransferKind::File,
                    false,
                )
                .unwrap();
            seen.lock().unwrap().clear();

            let cancelled = store.cancel_queued_transfer_if(msg_id, |_| true).unwrap();

            assert_eq!(cancelled, Some(file_id));
            assert_eq!(kinds(&seen), vec![MessageChangeKind::Removed]);
            let event = seen.lock().unwrap()[0];
            assert_eq!(event.message_id, msg_id);
            assert_eq!(event.contact_device_id, contact);
        }
    }
}
