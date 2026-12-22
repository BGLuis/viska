//! Superfície FFI de sessão e mensagem — Fase 3, F2.
//!
//! O núcleo Rust é síncrono por desenho (`viska_proto` não depende de nenhum
//! runtime assíncrono). Todo evento de rede — canal abriu, bytes chegaram —
//! nasce do lado Dart (`flutter_webrtc`/`mqtt_client`, Fase 3 F3/F4), que
//! então chama estes métodos de forma síncrona; os métodos abaixo são
//! request/response comuns, que o `flutter_rust_bridge` já despacha em thread
//! própria e devolve como `Future` ao Dart automaticamente.
//!
//! Única exceção: [`Core::subscribe_session_events`]. O estado de uma sessão
//! muda dentro do Rust sem que o Dart tenha chamado nada (o limiar de falhas
//! de AEAD leva a `Failed`, §11.1), então aqui há algo que só o Rust sabe e
//! precisa empurrar. O mesmo vale para [`Core::subscribe_transfer_events`]
//! (`ffi/transfer.rs`): só o Rust sabe quando uma oferta de arquivo chega. Não
//! crie outro `StreamSink` para o que o Dart já consegue descobrir perguntando;
//! eventos novos de transferência entram como variantes de `TransferEventKind`.

use std::collections::HashMap;
use std::sync::{Arc, MutexGuard};

use crate::ffi::core::Core;
use crate::ffi::error::FfiError;
use crate::ffi::types::{
    DeliveryStateDto, IncomingMessageDto, IncomingResultDto, MessageDirectionDto, MessageDto,
    MessageEventDto, MessageKindDto, SealedMessageDto, SessionStateEventDto, SessionStateKind,
    SessionStatusDto,
};
use crate::frb_generated::StreamSink;
use crate::message_events::MessageEventSink;
use crate::session_events::{PublishOnExit, SessionEventSink, SessionView};
use viska_proto::crypto::identity::DEVICE_ID_LEN;
use viska_proto::session::Session;
use viska_proto::wire::packet_type::PacketType;
use viska_proto::wire::plaintext::InnerPlaintext;
use viska_proto::wire::transport::Transport;

fn to_device_id(bytes: Vec<u8>) -> Result<[u8; DEVICE_ID_LEN], FfiError> {
    bytes.try_into().map_err(|_| FfiError::Internal)
}

impl Core {
    /// Abre (ou devolve, se já existir) a sessão com um contato pareado.
    ///
    /// Idempotente: chamadas repetidas para o mesmo contato nunca reabrem o
    /// handshake. `outgoing_handshake` vem preenchido em toda chamada feita
    /// enquanto formos iniciador e ainda não tivermos recebido a RESP — não
    /// só na primeira — porque mais de uma parte do app pode precisar desses
    /// bytes em momentos diferentes (o transporte WebRTC, para decidir quem
    /// oferta o SDP; o controlador de chat, para de fato publicar a mensagem
    /// de handshake assim que o canal abrir). Ver
    /// `viska_proto::session::Session::pending_outgoing_handshake`.
    pub fn ensure_session(&self, peer_device_id: Vec<u8>) -> Result<SessionStatusDto, FfiError> {
        let device_id = to_device_id(peer_device_id)?;
        // Declarado antes do lock de sessões, de propósito: é solto depois dele.
        let _publish = self.publish_on_exit(device_id);
        let mut sessions = self.lock_sessions()?;

        if let Some(session) = sessions.get(&device_id) {
            return Ok(status_dto(session));
        }

        self.open_session(&mut sessions, device_id, 0)
    }

    /// Descarta a sessão `Failed` (ou que passou do limiar de §11.2) e abre
    /// uma nova com o mesmo contato — o que `ensure_session` nunca faz.
    ///
    /// Só age quando a sessão realmente não serve: com ela `Established` sã ou
    /// em handshake, devolve o status atual sem tocar em nada, para um toque
    /// repetido na UI não derrubar uma sessão que acabou de se restabelecer.
    ///
    /// O par fica sabendo pelo que o Dart publica a seguir com
    /// [`Self::connect_signal`]: a INIT, se formos iniciador, ou um `REOPEN`,
    /// se formos respondedor (§11.4). A sessão dele segue viva até a nova
    /// provar a chave.
    ///
    /// Efeitos: textos em `Sending` voltam à fila (foram cifrados na sessão
    /// antiga e `flush_next_pending` os cifra de novo). Envios e recebimentos de
    /// arquivo não são tocados: não dependem da sessão (D15), e
    /// `Core::resume_transfers` reenvia a oferta ainda sem resposta na sessão
    /// nova (§7.5).
    pub fn reset_session(&self, peer_device_id: Vec<u8>) -> Result<SessionStatusDto, FfiError> {
        let device_id = to_device_id(peer_device_id)?;
        // Declarado antes do lock de sessões, de propósito: é solto depois dele.
        let _publish = self.publish_on_exit(device_id);
        let had_session = {
            let sessions = self.lock_sessions()?;
            match sessions.get(&device_id) {
                Some(session) if is_usable(session) => {
                    return Ok(status_dto(session));
                }
                Some(_) => true,
                None => false,
            }
        };

        // Antes de trocar a sessão: se alguma etapa do banco falhar, a sessão
        // velha continua lá e a pessoa pode tentar de novo, em vez de ficar com
        // uma sessão nova e textos presos em `Sending`.
        if had_session {
            self.store
                .requeue_sending_messages_for_contact(&device_id)?;
        }

        let mut sessions = self.lock_sessions()?;
        // A trava foi solta entre a checagem e aqui: um reset concorrente pode
        // já ter reaberto a sessão, e tirá-la de novo invalidaria a INIT que
        // ele entregou ao Dart.
        if let Some(session) = sessions.get(&device_id) {
            if is_usable(session) {
                return Ok(status_dto(session));
            }
        }
        // A geração continua da sessão descartada: a troca precisa aparecer no
        // evento mesmo que o estado novo seja igual ao antigo.
        let generation = sessions
            .remove(&device_id)
            .map_or(0, |old| old.generation().wrapping_add(1));
        self.open_session(&mut sessions, device_id, generation)
    }

    /// Passa a receber os eventos de mudança de estado das sessões, a partir
    /// do estado atual de cada uma (replay): um evento emitido antes da
    /// assinatura não se perderia para o Dart. Uma nova assinatura substitui
    /// a anterior.
    pub fn subscribe_session_events(
        &self,
        sink: StreamSink<SessionStateEventDto>,
    ) -> Result<(), FfiError> {
        self.set_session_event_sink(Box::new(move |event| {
            // Erro aqui é o Dart já ter fechado o stream: nada a fazer.
            let _ = sink.add(event);
        }))
    }

    /// Núcleo de [`Self::subscribe_session_events`], sem o `StreamSink`, para
    /// que os testes observem os eventos sem subir a ponte.
    pub(crate) fn set_session_event_sink(&self, sink: SessionEventSink) -> Result<(), FfiError> {
        let sessions = self.sessions.lock().map_err(|_| FfiError::Internal)?;
        let mut events = self.session_events.lock().map_err(|_| FfiError::Internal)?;
        events.set_sink(
            sink,
            sessions
                .iter()
                .map(|(id, session)| (*id, Some(snapshot(session)))),
        );
        Ok(())
    }

    /// Emite o estado atual da sessão de `device_id` se ele mudou desde o
    /// último evento entregue.
    pub(crate) fn publish_session(&self, device_id: &[u8; DEVICE_ID_LEN]) {
        let (Ok(sessions), Ok(mut events)) = (self.sessions.lock(), self.session_events.lock())
        else {
            return;
        };
        events.publish(device_id, sessions.get(device_id).map(snapshot));
    }

    /// Como [`Self::publish_session`] para todos os contatos já entregues —
    /// usado quando as sessões somem de uma vez (bloqueio do cofre).
    pub(crate) fn publish_all_sessions(&self) {
        let (Ok(sessions), Ok(mut events)) = (self.sessions.lock(), self.session_events.lock())
        else {
            return;
        };
        for id in events.published_ids() {
            events.publish(&id, sessions.get(&id).map(snapshot));
        }
    }

    /// Publica o estado da sessão ao sair do escopo, por qualquer caminho
    /// (inclusive `?`): as transições nascem em pontos demais para lembrar de
    /// chamar `publish_session` em cada `return`.
    pub(crate) fn publish_on_exit(&self, device_id: [u8; DEVICE_ID_LEN]) -> PublishOnExit<'_> {
        PublishOnExit {
            core: self,
            device_id,
        }
    }

    /// Abre a sessão com um contato pareado e a registra em `sessions`.
    fn open_session(
        &self,
        sessions: &mut HashMap<[u8; 16], Session>,
        device_id: [u8; DEVICE_ID_LEN],
        generation: u32,
    ) -> Result<SessionStatusDto, FfiError> {
        let (peer, _, _, _) = self
            .store
            .find_contact(&device_id)?
            .ok_or(FfiError::ContactNotFound)?;
        let suite_id = self.store.get_contact_suite_id(&device_id)?;
        let upgrade_suite = self
            .agreed_upgrades
            .lock()
            .ok()
            .and_then(|mut m| m.remove(&device_id));
        let id = self.identity.read().map_err(|_| FfiError::Internal)?;
        let (mut session, _) = Session::open_with_upgrade(&id, peer, suite_id, upgrade_suite)?;
        session.set_generation(generation);
        let status = status_dto(&session);
        sessions.insert(device_id, session);
        Ok(status)
    }

    /// Cifra um pacote `CONTROL_SUITES` para publicação no canal de dados (§6.2, `0x42`).
    pub fn build_control_suites(
        &self,
        peer_device_id: Vec<u8>,
    ) -> Result<Option<Vec<u8>>, FfiError> {
        let device_id = to_device_id(peer_device_id)?;
        // Declarado antes do lock de sessões, de propósito: é solto depois dele.
        let _publish = self.publish_on_exit(device_id);
        let mut sessions = self.lock_sessions()?;
        let session = sessions
            .get_mut(&device_id)
            .ok_or(FfiError::NoActiveSession)?;
        if !session.is_established() {
            return Ok(None);
        }
        match session.build_control_suites(Transport::DataChannel) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(viska_proto::Error::SuiteRetired(_)) => Err(FfiError::SuiteRetired),
            Err(_) => Ok(None),
        }
    }

    /// Cifra `body` como `MSG_TEXT` e persiste como `pending` antes de
    /// qualquer tentativa de envio — eco otimista: a UI mostra a mensagem
    /// mesmo que o transporte esteja indisponível no momento da chamada.
    ///
    /// `bytes` do DTO devolvido vem `None` quando a sessão ainda não está
    /// `Established` ou ainda não tem cadeia de envio (o respondedor só a
    /// ganha ao processar a primeira mensagem do iniciador): a mensagem já
    /// está persistida, e `flush_next_pending` a entrega assim que isso mudar.
    /// Quando devolve bytes, a linha passa a `Sending`; quem não conseguir
    /// enviá-los deve chamar `requeue_message`.
    pub fn seal_outgoing_text(
        &self,
        peer_device_id: Vec<u8>,
        body: String,
    ) -> Result<SealedMessageDto, FfiError> {
        let device_id = to_device_id(peer_device_id)?;
        // Declarado antes do lock de sessões, de propósito: é solto depois dele.
        let _publish = self.publish_on_exit(device_id);
        let created_at = viska_proto::util::time::unix_seconds() as i64;

        // Inserir sob o lock de sessões: impede que um `flush_next_pending`
        // concorrente leia a linha `Pending` antes de esta chamada cifrá-la e
        // marcá-la `Sending` (mesma invariante de `flush_next_pending`).
        let mut sessions = self.lock_sessions()?;

        // Se o corpo for uma reação, vincula à mensagem no banco local:
        if let Some((target_id, emoji)) =
            viska_proto::store::messages::parse_reaction_metadata(&body)
        {
            let _ = self
                .store
                .add_reaction_by_target(&target_id, &device_id, &emoji, created_at);
        }

        let message_id = self.store.insert_pending_message(
            &device_id,
            PacketType::MsgText,
            &body,
            created_at,
        )?;

        let bytes = match sessions.get_mut(&device_id) {
            Some(session) if session.can_send() => {
                if self
                    .store
                    .try_mark_message_sending(message_id)
                    .unwrap_or(false)
                {
                    match session.encrypt_outgoing(
                        PacketType::MsgText,
                        body.into_bytes(),
                        Transport::DataChannel,
                    ) {
                        Ok(ct) => {
                            if let Ok(cnt) = viska_proto::wire::envelope::counter(&ct) {
                                let _ = self
                                    .store
                                    .update_message_ratchet_counter(message_id, cnt as i64);
                            }
                            Some(ct)
                        }
                        Err(_) => {
                            let _ = self.store.requeue_message(message_id);
                            None
                        }
                    }
                } else {
                    None
                }
            }
            _ => None,
        };

        Ok(SealedMessageDto { message_id, bytes })
    }

    /// Entrada única dos bytes que chegam do par — `docs/protocol.md` §11.4.
    ///
    /// O Rust decide o que os bytes são (INIT, RESP, `REOPEN` ou envelope),
    /// pelo estado da sessão e pelo tamanho; o Dart só envia `reply` de volta,
    /// se vier. Abre a sessão se ela ainda não existir, com o papel de §4.
    /// Falha de decifragem devolve tudo `None`, sem distinguir a causa.
    ///
    /// Quando o par reabre (uma candidata é aberta), os textos deste contato
    /// que estavam em `Sending` viram `Unknown`: saíram pela sessão que o par
    /// provavelmente perdeu, e recifrá-los poderia entregá-los duas vezes.
    pub fn receive_incoming(
        &self,
        peer_device_id: Vec<u8>,
        bytes: Vec<u8>,
    ) -> Result<IncomingResultDto, FfiError> {
        let device_id = to_device_id(peer_device_id)?;
        // Declarado antes do lock de sessões, de propósito: é solto depois dele.
        let _publish = self.publish_on_exit(device_id);
        let mut sessions = self.lock_sessions()?;
        if !sessions.contains_key(&device_id) {
            self.open_session(&mut sessions, device_id, 0)?;
        }
        let session = sessions
            .get_mut(&device_id)
            .ok_or(FfiError::NoActiveSession)?;

        let received = {
            let id = self.identity.read().map_err(|_| FfiError::Internal)?;
            session.receive(&id, &bytes, Transport::DataChannel)?
        };
        self.record_suite_progress(&device_id, session);
        drop(sessions);

        // A sessão já mudou: um erro de banco daqui em diante não pode engolir
        // a resposta, senão o par fica sem RESP/INIT e a reabertura para.
        if received.candidate_opened {
            let _ = self
                .store
                .mark_sending_messages_unknown_for_contact(&device_id);
        }
        let message = match received.message {
            Some(inner) => match self.handle_incoming_plaintext(device_id, inner, &bytes) {
                Ok(message) => message,
                // Sem resposta a entregar, o erro sobe como antes; com uma, ela
                // vale mais que o aviso de falha de banco.
                Err(err) if received.reply.is_none() => return Err(err),
                Err(_) => None,
            },
            None => None,
        };
        Ok(IncomingResultDto {
            message,
            reply: received.reply,
        })
    }

    /// Bytes a publicar quando o canal com o contato conecta (§11.4): a INIT se
    /// formos iniciador esperando a RESP, um `REOPEN` novo se formos
    /// respondedor esperando a INIT, `None` se não há nada a anunciar. Abre a
    /// sessão se ela ainda não existir.
    ///
    /// Separado de `ensure_session` de propósito: cada `REOPEN` tem nonce e
    /// carimbo próprios, então gerá-lo numa simples consulta de status faria
    /// toda leitura produzir um sinal novo.
    pub fn connect_signal(&self, peer_device_id: Vec<u8>) -> Result<Option<Vec<u8>>, FfiError> {
        let device_id = to_device_id(peer_device_id)?;
        // Declarado antes do lock de sessões, de propósito: é solto depois dele.
        let _publish = self.publish_on_exit(device_id);
        let mut sessions = self.lock_sessions()?;
        if !sessions.contains_key(&device_id) {
            self.open_session(&mut sessions, device_id, 0)?;
        }
        let session = sessions
            .get_mut(&device_id)
            .ok_or(FfiError::NoActiveSession)?;
        Ok(session.connect_signal()?)
    }

    /// Guarda a suíte acordada para a próxima sessão e eleva a do contato
    /// quando a sessão atual já a confirmou (§10, D24).
    fn record_suite_progress(&self, device_id: &[u8; DEVICE_ID_LEN], session: &Session) {
        if let Some(upgrade) = session.agreed_upgrade_suite() {
            if let Ok(mut upgrades) = self.agreed_upgrades.lock() {
                upgrades.insert(*device_id, upgrade);
            }
        }
        let should_upgrade =
            session.should_upgrade_contact(self.store.get_contact_suite_id(device_id).unwrap_or(0));
        if should_upgrade {
            let _ = self
                .store
                .set_contact_suite_id(device_id, session.current_suite());
        }
    }

    /// Aplica um pacote já decifrado: persiste texto, processa recibo e
    /// controle de arquivo. `envelope` é o envelope de onde ele saiu, para o
    /// contador em claro.
    ///
    /// `MSG_TYPING` nunca é persistido (`docs/protocol.md` §6.2): devolve um
    /// DTO efêmero, sem `message_id`. `FILE_METADATA`/`FILE_FEEDBACK`/
    /// `FILE_COMPLETE`/`FILE_REJECT`/`FILE_CANCEL` são processados como efeito colateral e
    /// devolvem `None`; quem quer saber de uma oferta nova assina
    /// `Core::subscribe_transfer_events`. Falha ao processar um desses (CBOR
    /// malformado, `file_id` desconhecido) é silenciada — nunca deveria
    /// acontecer vindo de um par honesto. `FILE_SYMBOL` nunca chega aqui:
    /// vem pelo canal `file`, direto em `Core::ingest_incoming_file_symbol`.
    fn handle_incoming_plaintext(
        &self,
        device_id: [u8; DEVICE_ID_LEN],
        inner: InnerPlaintext,
        envelope: &[u8],
    ) -> Result<Option<IncomingMessageDto>, FfiError> {
        let received_at = viska_proto::util::time::unix_seconds() as i64;
        match inner.packet_type {
            PacketType::MsgText => {
                let body = std::str::from_utf8(&inner.body)
                    .map(str::to_owned)
                    .map_err(|_| FfiError::Internal)?;

                // Se o corpo for uma reação, vincula à mensagem no banco local:
                if let Some((target_id, emoji)) =
                    viska_proto::store::messages::parse_reaction_metadata(&body)
                {
                    let _ = self.store.add_reaction_by_target(
                        &target_id,
                        &device_id,
                        &emoji,
                        received_at,
                    );
                    return Ok(Some(IncomingMessageDto {
                        message_id: None,
                        body,
                        is_typing: false,
                        received_at_unix_secs: received_at,
                    }));
                }

                let message_id = self.store.insert_incoming_message(
                    &device_id,
                    PacketType::MsgText,
                    &body,
                    received_at,
                )?;
                if let Ok(cnt) = viska_proto::wire::envelope::counter(envelope) {
                    let _ = self
                        .store
                        .update_message_ratchet_counter(message_id, cnt as i64);
                }
                Ok(Some(IncomingMessageDto {
                    message_id: Some(message_id),
                    body,
                    is_typing: false,
                    received_at_unix_secs: received_at,
                }))
            }
            PacketType::MsgReceipt => {
                if let Some(target_id) =
                    viska_proto::store::messages::parse_receipt_target_id(&inner.body)
                {
                    let _ = self.store.mark_delivered_by_target(&target_id, &device_id);
                }
                Ok(None)
            }
            PacketType::MsgTyping => Ok(Some(IncomingMessageDto {
                message_id: None,
                body: String::new(),
                is_typing: true,
                received_at_unix_secs: received_at,
            })),
            PacketType::FileMetadata => {
                let _ = self.handle_incoming_file_metadata(device_id, inner.body);
                Ok(None)
            }
            PacketType::FileFeedback => {
                let _ = self.handle_incoming_file_feedback(device_id, &inner.body);
                Ok(None)
            }
            PacketType::FileComplete => {
                let _ = self.handle_incoming_file_complete(&inner.body);
                Ok(None)
            }
            PacketType::FileReject => {
                let _ = self.handle_incoming_file_reject(device_id, &inner.body);
                Ok(None)
            }
            PacketType::FileCancel => {
                let _ = self.handle_incoming_file_cancel(device_id, &inner.body);
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// Cifra e empacota um recibo de entrega (MSG_RECEIPT) confirmando o recebimento de uma mensagem.
    pub fn seal_outgoing_receipt(
        &self,
        peer_device_id: Vec<u8>,
        target_id: String,
    ) -> Result<SealedMessageDto, FfiError> {
        let device_id = to_device_id(peer_device_id)?;
        // Declarado antes do lock de sessões, de propósito: é solto depois dele.
        let _publish = self.publish_on_exit(device_id);
        let mut sessions = self.lock_sessions()?;
        let session = sessions
            .get_mut(&device_id)
            .ok_or(FfiError::NoActiveSession)?;

        let payload = format!(r#"{{"v":1,"type":"receipt","targetId":"{}"}}"#, target_id);
        let bytes = session
            .encrypt_outgoing(
                PacketType::MsgReceipt,
                payload.into_bytes(),
                Transport::DataChannel,
            )
            .ok();

        Ok(SealedMessageDto {
            message_id: 0,
            bytes,
        })
    }

    /// Marca uma mensagem de saída como entregue ao transporte — chamar só
    /// depois que o envio de rede (`RTCDataChannel.send` ou equivalente) não
    /// lançar erro.
    pub fn mark_message_sent(&self, message_id: i64) -> Result<(), FfiError> {
        self.store.mark_message_sent(message_id)?;
        Ok(())
    }

    /// Devolve à fila uma mensagem que foi cifrada mas não chegou a sair
    /// (`sendToContact` falhou), para a próxima drenagem tentá-la de novo.
    /// Só afeta mensagens `sending`.
    pub fn requeue_message(&self, message_id: i64) -> Result<(), FfiError> {
        self.store.requeue_message(message_id)?;
        Ok(())
    }

    /// Devolve à fila um texto `Unknown` (não se sabe se chegou ao par), por
    /// pedido explícito da pessoa. Mantém a linha e o `global_id`; o chamador
    /// drena a fila em seguida. Só afeta mensagens `unknown`.
    pub fn resend_unknown_message(&self, message_id: i64) -> Result<(), FfiError> {
        self.store.resend_unknown_message(message_id)?;
        Ok(())
    }

    /// Marca uma mensagem de saída como falha — chamar quando o envio de um
    /// arquivo é interrompido por queda do transporte. Só afeta mensagens
    /// ainda `pending`.
    pub fn mark_message_failed(&self, message_id: i64) -> Result<(), FfiError> {
        self.store.mark_message_failed(message_id)?;
        Ok(())
    }

    /// Marca uma mensagem de saída como confirmada pelo par (via MSG_RECEIPT).
    pub fn mark_message_delivered(&self, message_id: i64) -> Result<(), FfiError> {
        self.store.mark_message_delivered(message_id)?;
        Ok(())
    }

    /// Cifra a próxima mensagem `pending` de um contato — chamar em laço ao
    /// drenar a fila, uma linha por vez.
    ///
    /// Selar uma única linha por chamada evita que uma queda do transporte no
    /// meio de um lote queime contadores do ratchet para mensagens que nem
    /// chegaram a ser tentadas no fio. Para na primeira falha de cifragem (ex.:
    /// `needs_rehandshake`): as mensagens seguintes continuam `pending` para
    /// a próxima tentativa, em vez de pular uma no meio da fila e quebrar a
    /// ordem de entrega.
    pub fn flush_next_pending(
        &self,
        peer_device_id: Vec<u8>,
    ) -> Result<Option<SealedMessageDto>, FfiError> {
        let device_id = to_device_id(peer_device_id)?;
        // Declarado antes do lock de sessões, de propósito: é solto depois dele.
        let _publish = self.publish_on_exit(device_id);
        // Consultar e marcar sob o lock de sessões: duas drenagens concorrentes
        // não podem ver a mesma linha `Pending` antes de a primeira marcá-la
        // `Sending`.
        let mut sessions = self.lock_sessions()?;
        let Some(message) = self.store.next_pending_message(&device_id)? else {
            return Ok(None);
        };

        let session = sessions
            .get_mut(&device_id)
            .ok_or(FfiError::NoActiveSession)?;
        if !session.can_send() {
            return Ok(None);
        }

        // Marca `Sending` antes de cifrar: se o banco falhar, o laço para sem
        // consumir nenhum contador do ratchet.
        if !self.store.try_mark_message_sending(message.id)? {
            return Ok(None);
        }
        match session.encrypt_outgoing(
            PacketType::MsgText,
            message.body.into_bytes(),
            Transport::DataChannel,
        ) {
            Ok(bytes) => {
                if let Ok(cnt) = viska_proto::wire::envelope::counter(&bytes) {
                    let _ = self
                        .store
                        .update_message_ratchet_counter(message.id, cnt as i64);
                }
                Ok(Some(SealedMessageDto {
                    message_id: message.id,
                    bytes: Some(bytes),
                }))
            }
            Err(_) => {
                let _ = self.store.requeue_message(message.id);
                Ok(None)
            }
        }
    }

    /// Status atual da sessão com um contato, sem alterar nada — `None` se
    /// `ensure_session` nunca foi chamado para ele.
    pub fn session_status(
        &self,
        peer_device_id: Vec<u8>,
    ) -> Result<Option<SessionStatusDto>, FfiError> {
        let device_id = to_device_id(peer_device_id)?;
        let sessions = self.lock_sessions()?;
        Ok(sessions.get(&device_id).map(status_dto))
    }

    /// Mensagens de um contato com paginação opcional (`since_id`, `limit`).
    pub fn list_messages_paginated(
        &self,
        peer_device_id: Vec<u8>,
        since_id: Option<i64>,
        limit: Option<usize>,
    ) -> Result<Vec<MessageDto>, FfiError> {
        self.ensure_not_locked()?;
        let device_id = to_device_id(peer_device_id)?;
        // A expiração não tem timer: quem olha a timeline é quem a dispara.
        // Falha da varredura não pode esconder a timeline.
        let _ = self.enforce_transfer_deadlines();
        let stored = self
            .store
            .list_messages_paginated(&device_id, since_id, limit)?;
        let transfers = self.lock_transfers()?;
        let claims = self.lock_claims()?;
        Ok(stored
            .into_iter()
            .map(|msg| {
                let active = msg
                    .file_id
                    .is_some_and(|fid| transfers.contains_key(&fid) || claims.contains(&fid));
                message_dto(msg, active)
            })
            .collect())
    }

    /// Uma mensagem pelo `id`, para o Dart atualizar só aquela linha quando um
    /// `MessageEventDto` chega. `None` se ela já não existe (ou se a lista a
    /// esconde, como os comandos de reação).
    pub fn get_message(&self, message_id: i64) -> Result<Option<MessageDto>, FfiError> {
        self.ensure_not_locked()?;
        let Some(msg) = self.store.get_message(message_id)? else {
            return Ok(None);
        };
        let active = match msg.file_id {
            Some(fid) => self.has_active_transfer(&fid)?,
            None => false,
        };
        Ok(Some(message_dto(msg, active)))
    }

    /// Passa a receber os eventos de mudança em mensagens e põe a expiração
    /// para correr no Rust. Não há replay: quem assina lê a timeline depois,
    /// e o que mudar entre as duas coisas chega como evento. Uma nova
    /// assinatura substitui a anterior.
    pub fn subscribe_message_events(
        &self,
        sink: StreamSink<MessageEventDto>,
    ) -> Result<(), FfiError> {
        self.set_message_event_sink(Box::new(move |event| {
            // Erro aqui é o Dart já ter fechado o stream: nada a fazer.
            let _ = sink.add(event);
        }))
    }

    /// Núcleo de [`Self::subscribe_message_events`], sem o `StreamSink`, para
    /// que os testes observem os eventos sem subir a ponte.
    pub(crate) fn set_message_event_sink(&self, sink: MessageEventSink) -> Result<(), FfiError> {
        self.message_events
            .lock()
            .map_err(|_| FfiError::Internal)?
            .set_sink(sink);
        // Quem assina é a `Core` de verdade; a do cofre-isca nunca chega aqui.
        if !self
            .expiry_started
            .swap(true, std::sync::atomic::Ordering::AcqRel)
            && !crate::expiry::spawn(Arc::clone(&self.store), Arc::clone(&self.expiry_wake))
        {
            // Só conta como iniciada se a thread subiu; a próxima assinatura tenta de novo.
            self.expiry_started
                .store(false, std::sync::atomic::Ordering::Release);
        }
        Ok(())
    }

    /// Todas as mensagens já trocadas com um contato, mais antigas primeiro
    /// — histórico completo para a tela de chat abrir com.
    pub fn list_messages(&self, peer_device_id: Vec<u8>) -> Result<Vec<MessageDto>, FfiError> {
        self.list_messages_paginated(peer_device_id, None, None)
    }

    pub(super) fn lock_sessions(
        &self,
    ) -> Result<MutexGuard<'_, HashMap<[u8; 16], Session>>, FfiError> {
        self.ensure_not_locked()?;
        self.sessions.lock().map_err(|_| FfiError::Internal)
    }
}

/// `message.packet_type` só é `MsgText` ou `AudioChunk` (Fase 5) — os
/// únicos dois que `store::messages::reject_typing` deixa passar. Para
/// `AudioChunk`, `body` é `hex(file_id)` (convenção de `ffi/transfer.rs`,
/// que é quem escreve essas linhas) — um valor que não decodifica como hex
/// vira `audio_file_id: None` em vez de erro, mesma política de "nunca
/// panica com dado próprio corrompido" do resto da fronteira FFI.
fn message_dto(
    message: viska_proto::store::messages::StoredMessage,
    has_active_transfer: bool,
) -> MessageDto {
    let direction = match message.direction {
        viska_proto::store::messages::Direction::Outgoing => MessageDirectionDto::Outgoing,
        viska_proto::store::messages::Direction::Incoming => MessageDirectionDto::Incoming,
    };
    let delivery_state = match message.delivery_state {
        viska_proto::store::messages::DeliveryState::Pending => DeliveryStateDto::Pending,
        viska_proto::store::messages::DeliveryState::Sent => DeliveryStateDto::Sent,
        viska_proto::store::messages::DeliveryState::Delivered => DeliveryStateDto::Delivered,
        viska_proto::store::messages::DeliveryState::Failed => DeliveryStateDto::Failed,
        viska_proto::store::messages::DeliveryState::Sending => DeliveryStateDto::Sending,
        viska_proto::store::messages::DeliveryState::Rejected => DeliveryStateDto::Rejected,
        viska_proto::store::messages::DeliveryState::Expired => DeliveryStateDto::Expired,
        viska_proto::store::messages::DeliveryState::Unknown => DeliveryStateDto::Unknown,
    };

    let (kind, body, audio_file_id) =
        if message.packet_type == viska_proto::wire::packet_type::PacketType::AudioChunk {
            (
                MessageKindDto::VoiceNote,
                String::new(),
                hex::decode(&message.body).ok(),
            )
        } else if message.packet_type == viska_proto::wire::packet_type::PacketType::FileMetadata {
            (MessageKindDto::File, message.body, None)
        } else {
            (MessageKindDto::Text, message.body, None)
        };

    let can_cancel_queued = message.can_cancel_queued && !has_active_transfer;
    let cancellable_file_id = message
        .file_id
        .filter(|_| message.has_live_transfer && !can_cancel_queued)
        .map(|file_id| file_id.to_vec());

    MessageDto {
        id: message.id,
        global_id: message.global_id,
        direction,
        kind,
        body,
        audio_file_id,
        delivery_state,
        created_at_unix_secs: message.created_at_unix_secs,
        is_ephemeral: message.is_ephemeral,
        reply_to_id: message.reply_to_id,
        view_once: message.view_once,
        reactions: message.reactions,
        can_cancel_queued,
        cancellable_file_id,
    }
}

/// Sessão que não precisa de `reset_session`: nem falhou, nem passou do limiar
/// de §11.2. Regra única para a checagem de antes e a de depois da trava.
fn is_usable(session: &Session) -> bool {
    !session.is_failed() && !session.needs_rehandshake()
}

fn session_state(session: &Session) -> SessionStateKind {
    if session.is_failed() {
        SessionStateKind::Failed
    } else if session.is_established() {
        SessionStateKind::Established
    } else {
        SessionStateKind::Handshaking
    }
}

/// Sem passar por `status_dto`: este cálculo roda ao sair de todo método que
/// mexe em sessão, e `status_dto` copiaria a INIT pendente só para descartá-la.
fn snapshot(session: &Session) -> SessionView {
    SessionView {
        state: session_state(session),
        needs_rehandshake: session.needs_rehandshake(),
        generation: session.generation(),
        renewing: session.is_renewing(),
    }
}

fn status_dto(session: &Session) -> SessionStatusDto {
    let state = session_state(session);
    let outgoing_handshake = session.pending_outgoing_handshake().map(<[u8]>::to_vec);

    SessionStatusDto {
        state,
        needs_rehandshake: session.needs_rehandshake(),
        outgoing_handshake,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::core::Core;
    use crate::ffi::types::MessageEventKind;

    fn open_core(dir: &tempfile::TempDir) -> Core {
        Core::open(dir.path().to_str().unwrap().to_owned()).unwrap()
    }

    /// Duas `Core` pareadas, cada uma com o `device_id` da outra (capturado
    /// do `ContactDto` que o próprio pareamento devolve, não recalculado à
    /// mão a partir do QR).
    struct PairedCores {
        _dir_a: tempfile::TempDir,
        core_a: Core,
        device_id_a: Vec<u8>,
        _dir_b: tempfile::TempDir,
        core_b: Core,
        device_id_b: Vec<u8>,
    }

    fn paired_pair() -> PairedCores {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let core_a = open_core(&dir_a);
        let core_b = open_core(&dir_b);
        let contact_a_seen_by_b = core_b.pair_from_qr(core_a.my_qr_payload(), None).unwrap();
        let contact_b_seen_by_a = core_a.pair_from_qr(core_b.my_qr_payload(), None).unwrap();

        let mut result = PairedCores {
            _dir_a: dir_a,
            core_a,
            device_id_a: contact_a_seen_by_b.device_id,
            _dir_b: dir_b,
            core_b,
            device_id_b: contact_b_seen_by_a.device_id,
        };

        // `LocalIdentity::generate` é aleatória, então sem isso metade das
        // execuções teria "a" como respondedora — que não pode enviar nada
        // antes de processar a primeira mensagem do iniciador (mesmo motivo
        // do `pair()` em `viska_proto::session::tests`). Garantir que "a" é
        // sempre quem inicia deixa os testes que mandam uma mensagem logo
        // após `establish()` determinísticos.
        if !result
            .core_a
            .identity
            .read()
            .unwrap()
            .public()
            .is_before(&result.core_b.identity.read().unwrap().public())
        {
            std::mem::swap(&mut result.core_a, &mut result.core_b);
            std::mem::swap(&mut result.device_id_a, &mut result.device_id_b);
            std::mem::swap(&mut result._dir_a, &mut result._dir_b);
        }

        result
    }

    /// Completa o handshake entre dois `Core` já pareados, trocando os bytes
    /// de sessão diretamente (sem sinalização de verdade) — mesmo caminho
    /// que `webrtc_transport`/`mqtt.dart` vão seguir na Fase 3 completa.
    fn establish(core_a: &Core, device_id_a: Vec<u8>, core_b: &Core, device_id_b: Vec<u8>) {
        let status_a = core_a.ensure_session(device_id_b.clone()).unwrap();
        let status_b = core_b.ensure_session(device_id_a.clone()).unwrap();

        // Exatamente um dos dois é iniciador — `pair()` não garante ordem
        // aqui como em `viska_proto::session::tests`, então descobrimos qual
        // é qual pelo DTO.
        // `initiator_peer`/`responder_peer` são o `device_id` que cada lado
        // usa para se referir à SESSÃO com o outro — nunca o próprio
        // `device_id` (o mapa de sessões de cada `Core` é indexado pelo
        // `device_id` do par, não pelo seu próprio).
        let (initiator_core, initiator_peer, responder_core, responder_peer, init) =
            match (status_a.outgoing_handshake, status_b.outgoing_handshake) {
                (Some(init), None) => (core_a, device_id_b, core_b, device_id_a, init),
                (None, Some(init)) => (core_b, device_id_a, core_a, device_id_b, init),
                other => panic!("exatamente um dos dois deveria ser iniciador: {other:?}"),
            };

        let resp = responder_core
            .feed_handshake(responder_peer, init)
            .unwrap()
            .expect("respondedor sempre devolve a RESP");
        // A resposta do iniciador é o anúncio de suítes (§10.2); estes testes
        // não precisam dele, e o respondedor só ganha cadeia de envio com a
        // primeira mensagem de verdade (`give_b_a_send_chain`).
        initiator_core.feed_handshake(initiator_peer, resp).unwrap();
    }

    #[test]
    fn ensure_session_is_idempotent_and_never_reopens_handshake() {
        let p = paired_pair();

        let first = p.core_a.ensure_session(p.device_id_b.clone()).unwrap();
        let second = p.core_a.ensure_session(p.device_id_b).unwrap();

        // `paired_pair()` não controla quem é iniciador (ao contrário do
        // `pair()` de `viska_proto::session::tests`), então este teste
        // cobre os dois papéis possíveis: enquanto a RESP não chega,
        // `outgoing_handshake` é estável — sempre `None` para quem
        // responde, sempre os mesmos bytes para quem inicia — nunca uma
        // segunda INIT diferente da primeira.
        assert_eq!(first.outgoing_handshake, second.outgoing_handshake);
        assert_eq!(first.state, second.state);
        // `paired_pair()` garante que `core_a` é sempre quem inicia.
        assert!(first.outgoing_handshake.is_some());
    }

    #[test]
    fn outgoing_handshake_clears_while_pending_and_is_none_after_establishing() {
        let p = paired_pair();

        let before = p.core_a.ensure_session(p.device_id_b.clone()).unwrap();
        assert!(
            before.outgoing_handshake.is_some(),
            "core_a é sempre iniciadora (paired_pair garante a ordem)"
        );

        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );

        let after = p.core_a.ensure_session(p.device_id_b).unwrap();
        assert_eq!(after.state, SessionStateKind::Established);
        assert_eq!(after.outgoing_handshake, None);
    }

    #[test]
    fn ensure_session_for_unknown_contact_fails() {
        let dir = tempfile::tempdir().unwrap();
        let core = open_core(&dir);
        assert_eq!(
            core.ensure_session(vec![0u8; 16]),
            Err(FfiError::ContactNotFound)
        );
    }

    #[test]
    fn full_handshake_establishes_session_on_both_sides() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );

        assert_eq!(
            p.core_a
                .session_status(p.device_id_b)
                .unwrap()
                .unwrap()
                .state,
            SessionStateKind::Established
        );
        assert_eq!(
            p.core_b
                .session_status(p.device_id_a)
                .unwrap()
                .unwrap()
                .state,
            SessionStateKind::Established
        );
    }

    #[test]
    fn ciphertext_from_one_side_decrypts_on_other_and_persists() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );

        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "oi, bob".to_string())
            .unwrap();
        assert!(
            sealed.bytes.is_some(),
            "sessão já estava Established — deveria cifrar na hora"
        );

        let received = p
            .core_b
            .decrypt_incoming(p.device_id_a, sealed.bytes.unwrap())
            .unwrap()
            .expect("mensagem legítima nunca deveria ser descartada");
        assert_eq!(received.body, "oi, bob");
        assert!(!received.is_typing);
        assert!(received.message_id.is_some());
    }

    #[test]
    fn list_messages_brings_history_from_both_directions_in_order() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );

        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "de a para b".to_string())
            .unwrap();
        p.core_b
            .decrypt_incoming(p.device_id_a.clone(), sealed.bytes.unwrap())
            .unwrap();

        let history_a = p.core_a.list_messages(p.device_id_b).unwrap();
        assert_eq!(history_a.len(), 1);
        assert_eq!(history_a[0].direction, MessageDirectionDto::Outgoing);
        assert_eq!(history_a[0].body, "de a para b");

        let history_b = p.core_b.list_messages(p.device_id_a).unwrap();
        assert_eq!(history_b.len(), 1);
        assert_eq!(history_b[0].direction, MessageDirectionDto::Incoming);
        assert_eq!(history_b[0].delivery_state, DeliveryStateDto::Delivered);
        assert_eq!(history_b[0].body, "de a para b");
    }

    #[test]
    fn list_messages_for_contact_without_messages_returns_empty() {
        let p = paired_pair();
        let history = p.core_a.list_messages(p.device_id_b).unwrap();
        assert!(history.is_empty());
    }

    #[test]
    fn message_sent_before_session_ready_stays_pending_and_flush_next_pending_delivers_it() {
        let p = paired_pair();

        // `seal_outgoing_text` antes mesmo de `ensure_session`: nenhuma
        // sessão em memória ainda, então `bytes` tem que vir `None`, mas a
        // mensagem já precisa estar persistida.
        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "mensagem adiantada".to_string())
            .unwrap();
        assert!(sealed.bytes.is_none());

        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );

        let flushed = p.core_a.flush_next_pending(p.device_id_b).unwrap().unwrap();
        assert_eq!(flushed.message_id, sealed.message_id);
        assert!(flushed.bytes.is_some());
    }

    #[test]
    fn flush_next_pending_without_sending_chain_returns_empty_and_keeps_row_pending() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        // `core_b` é o respondedor: sem cadeia de envio até ler a primeira
        // mensagem do iniciador.
        let sealed = p
            .core_b
            .seal_outgoing_text(p.device_id_a.clone(), "adiantada".to_string())
            .unwrap();
        assert!(sealed.bytes.is_none());

        let flushed = p.core_b.flush_next_pending(p.device_id_a.clone()).unwrap();

        assert!(flushed.is_none());
        let listed = p.core_b.list_messages(p.device_id_a).unwrap();
        assert_eq!(listed[0].delivery_state, DeliveryStateDto::Pending);
    }

    #[test]
    fn responder_pending_flushes_after_first_message_from_initiator() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        let sealed = p
            .core_b
            .seal_outgoing_text(p.device_id_a.clone(), "adiantada".to_string())
            .unwrap();
        let first = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "primeira".to_string())
            .unwrap();
        p.core_b
            .decrypt_incoming(p.device_id_a.clone(), first.bytes.unwrap())
            .unwrap();

        let flushed = p
            .core_b
            .flush_next_pending(p.device_id_a.clone())
            .unwrap()
            .unwrap();

        assert_eq!(flushed.message_id, sealed.message_id);
        assert!(flushed.bytes.is_some());
    }

    #[test]
    fn flush_next_pending_does_not_send_a_file_row_as_text() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        let id: [u8; 16] = p.device_id_b.clone().try_into().unwrap();
        p.core_a
            .store
            .insert_pending_message(
                &id,
                viska_proto::wire::packet_type::PacketType::FileMetadata,
                "segredo.pdf",
                1,
            )
            .unwrap();

        let flushed = p.core_a.flush_next_pending(p.device_id_b.clone()).unwrap();

        assert!(flushed.is_none());
        let listed = p.core_a.list_messages(p.device_id_b).unwrap();
        assert_eq!(listed[0].delivery_state, DeliveryStateDto::Pending);
    }

    #[test]
    fn flush_next_pending_marks_rows_sending_so_a_second_flush_is_empty() {
        let p = paired_pair();
        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "uma só vez".to_string())
            .unwrap();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );

        let first = p
            .core_a
            .flush_next_pending(p.device_id_b.clone())
            .unwrap()
            .unwrap();
        let second = p.core_a.flush_next_pending(p.device_id_b.clone()).unwrap();

        assert_eq!(first.message_id, sealed.message_id);
        assert!(second.is_none());
        let listed = p.core_a.list_messages(p.device_id_b).unwrap();
        assert_eq!(listed[0].delivery_state, DeliveryStateDto::Sending);
    }

    #[test]
    fn seal_outgoing_text_with_ready_chain_marks_row_sending() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );

        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "direto".to_string())
            .unwrap();

        assert!(sealed.bytes.is_some());
        let listed = p.core_a.list_messages(p.device_id_b).unwrap();
        assert_eq!(listed[0].delivery_state, DeliveryStateDto::Sending);
    }

    #[test]
    fn requeue_message_returns_sending_row_to_the_queue() {
        let p = paired_pair();
        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "volta".to_string())
            .unwrap();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        p.core_a.flush_next_pending(p.device_id_b.clone()).unwrap();

        p.core_a.requeue_message(sealed.message_id).unwrap();

        let again = p.core_a.flush_next_pending(p.device_id_b).unwrap().unwrap();
        assert_eq!(again.message_id, sealed.message_id);
    }

    #[test]
    fn requeue_message_does_not_demote_a_sent_row() {
        let p = paired_pair();
        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "já saiu".to_string())
            .unwrap();
        p.core_a.mark_message_sent(sealed.message_id).unwrap();

        p.core_a.requeue_message(sealed.message_id).unwrap();

        let listed = p.core_a.list_messages(p.device_id_b).unwrap();
        assert_eq!(listed[0].delivery_state, DeliveryStateDto::Sent);
    }

    #[test]
    fn reopening_core_marks_sending_messages_unknown() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let core_a = Core::open(dir_a.path().to_str().unwrap().to_string()).unwrap();
        let core_b = Core::open(dir_b.path().to_str().unwrap().to_string()).unwrap();
        let contact = core_a.pair_from_qr(core_b.my_qr_payload(), None).unwrap();
        let device_id: [u8; 16] = contact.device_id.clone().try_into().unwrap();
        let id = core_a
            .store
            .insert_pending_message(
                &device_id,
                viska_proto::wire::packet_type::PacketType::MsgText,
                "oi",
                1,
            )
            .unwrap();
        core_a.store.mark_message_sending(id).unwrap();
        drop(core_a);

        let reopened = Core::open(dir_a.path().to_str().unwrap().to_string()).unwrap();

        let listed = reopened.list_messages(contact.device_id).unwrap();
        assert_eq!(listed[0].delivery_state, DeliveryStateDto::Unknown);
    }

    #[test]
    fn locking_core_marks_sending_messages_unknown() {
        let p = paired_pair();
        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "em voo".to_string())
            .unwrap();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        p.core_a.flush_next_pending(p.device_id_b.clone()).unwrap();

        p.core_a.lock().unwrap();
        p.core_a.unlock().unwrap();

        let listed = p.core_a.list_messages(p.device_id_b).unwrap();
        assert_eq!(listed[0].id, sealed.message_id);
        assert_eq!(listed[0].delivery_state, DeliveryStateDto::Unknown);
    }

    #[test]
    fn reopening_core_fails_pending_file_sends() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let core_a = Core::open(dir_a.path().to_str().unwrap().to_string()).unwrap();
        let core_b = Core::open(dir_b.path().to_str().unwrap().to_string()).unwrap();
        let contact = core_a.pair_from_qr(core_b.my_qr_payload(), None).unwrap();
        let device_id: [u8; 16] = contact.device_id.clone().try_into().unwrap();
        let arquivo = core_a
            .store
            .insert_pending_message(
                &device_id,
                viska_proto::wire::packet_type::PacketType::FileMetadata,
                "a.bin",
                1,
            )
            .unwrap();
        let texto = core_a
            .store
            .insert_pending_message(
                &device_id,
                viska_proto::wire::packet_type::PacketType::MsgText,
                "oi",
                2,
            )
            .unwrap();
        drop(core_a);

        let reopened = Core::open(dir_a.path().to_str().unwrap().to_string()).unwrap();

        let states: Vec<_> = reopened
            .list_messages(contact.device_id)
            .unwrap()
            .into_iter()
            .map(|m| (m.id, m.delivery_state))
            .collect();
        assert!(states.contains(&(arquivo, DeliveryStateDto::Failed)));
        assert!(states.contains(&(texto, DeliveryStateDto::Pending)));
    }

    /// Texto selado antes da sessão e já drenado: a linha fica `Sending`.
    fn sending_text(p: &PairedCores) -> i64 {
        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "oi".to_string())
            .unwrap();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        p.core_a.flush_next_pending(p.device_id_b.clone()).unwrap();
        sealed.message_id
    }

    #[test]
    fn unknown_text_is_not_redrained_by_flush_next_pending() {
        let p = paired_pair();
        sending_text(&p);

        p.core_a.store.mark_sending_messages_unknown().unwrap();

        let listed = p.core_a.list_messages(p.device_id_b.clone()).unwrap();
        assert_eq!(listed[0].delivery_state, DeliveryStateDto::Unknown);
        assert!(p
            .core_a
            .flush_next_pending(p.device_id_b)
            .unwrap()
            .is_none());
    }

    #[test]
    fn resend_unknown_message_requeues_the_same_row_for_the_next_drain() {
        let p = paired_pair();
        let id = sending_text(&p);
        p.core_a.store.mark_sending_messages_unknown().unwrap();

        p.core_a.resend_unknown_message(id).unwrap();
        let flushed = p
            .core_a
            .flush_next_pending(p.device_id_b.clone())
            .unwrap()
            .unwrap();

        assert_eq!(flushed.message_id, id);
        let listed = p.core_a.list_messages(p.device_id_b).unwrap();
        assert_eq!(listed[0].delivery_state, DeliveryStateDto::Sending);
    }

    #[test]
    fn resend_unknown_message_ignores_a_row_that_is_not_unknown() {
        let p = paired_pair();
        let id = sending_text(&p);

        p.core_a.resend_unknown_message(id).unwrap();

        let listed = p.core_a.list_messages(p.device_id_b).unwrap();
        assert_eq!(listed[0].delivery_state, DeliveryStateDto::Sending);
    }

    #[test]
    fn late_mark_message_sent_promotes_unknown_to_sent() {
        let p = paired_pair();
        let id = sending_text(&p);
        p.core_a.store.mark_sending_messages_unknown().unwrap();

        p.core_a.mark_message_sent(id).unwrap();

        let listed = p.core_a.list_messages(p.device_id_b).unwrap();
        assert_eq!(listed[0].delivery_state, DeliveryStateDto::Sent);
    }

    #[test]
    fn mark_message_failed_shows_up_in_listing() {
        let p = paired_pair();
        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "x".to_string())
            .unwrap();

        p.core_a.mark_message_failed(sealed.message_id).unwrap();

        let listed = p.core_a.list_messages(p.device_id_b).unwrap();
        assert_eq!(listed[0].delivery_state, DeliveryStateDto::Failed);
    }

    #[test]
    fn mark_message_sent_does_not_error_for_existing_id() {
        let p = paired_pair();

        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b, "x".to_string())
            .unwrap();
        p.core_a.mark_message_sent(sealed.message_id).unwrap();
    }

    #[test]
    fn tampered_envelope_is_discarded_as_none_without_persisting() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );

        let mut sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b, "sera adulterada".to_string())
            .unwrap()
            .bytes
            .unwrap();
        let last = sealed.len() - 1;
        sealed[last] ^= 0xff;

        let result = p.core_b.decrypt_incoming(p.device_id_a, sealed).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn view_once_message_is_destroyed_on_mark_message_read() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );

        let view_once_payload = r#"{"v":1,"type":"text","text":"segredo efêmero","viewOnce":true}"#;
        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), view_once_payload.to_string())
            .unwrap();
        let incoming = p
            .core_b
            .decrypt_incoming(p.device_id_a.clone(), sealed.bytes.unwrap())
            .unwrap()
            .expect("mensagem válida deve ser decifrada");

        let msg_id = incoming.message_id.expect("deve ter message_id");

        // Antes de ler: corpo íntegro e flag view_once ativo
        let history = p.core_b.list_messages(p.device_id_a.clone()).unwrap();
        assert_eq!(history.len(), 1);
        assert!(history[0].view_once);
        assert_eq!(history[0].body, view_once_payload);

        // Marca como lida
        p.core_b.mark_message_read(msg_id).unwrap();

        // Após leitura: list_messages devolve o marcador de expirada
        let history_after = p.core_b.list_messages(p.device_id_a).unwrap();
        assert_eq!(history_after.len(), 1);
        assert!(history_after[0].view_once);
        assert_eq!(history_after[0].body, "<mensagem expirada e destruída>");
    }

    #[test]
    fn reactions_target_global_id_across_cores_with_different_message_counts() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );

        let dev_b: [u8; 16] = p.device_id_b.clone().try_into().unwrap();
        let dev_a: [u8; 16] = p.device_id_a.clone().try_into().unwrap();

        // 1. Cria contagens diferentes de mensagens prévias nos dois bancos
        for i in 1..=2 {
            p.core_a
                .store
                .insert_incoming_message(
                    &dev_b,
                    PacketType::MsgText,
                    &format!("msg prévia A {}", i),
                    1000 + i,
                )
                .unwrap();
        }

        for i in 1..=5 {
            p.core_b
                .store
                .insert_incoming_message(
                    &dev_a,
                    PacketType::MsgText,
                    &format!("msg prévia B {}", i),
                    1000 + i,
                )
                .unwrap();
        }

        // 2. A envia uma mensagem com identificador global único no corpo
        let global_id = "msg-global-uuid-12345678";
        let message_payload = format!(
            r#"{{"v":1,"type":"text","id":"{}","text":"Mensagem alvo de reação"}}"#,
            global_id
        );

        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), message_payload)
            .unwrap();
        let incoming = p
            .core_b
            .decrypt_incoming(p.device_id_a.clone(), sealed.bytes.unwrap())
            .unwrap()
            .expect("mensagem válida deve ser decifrada");

        let msg_b_id = incoming.message_id.expect("deve ter rowid no receptor");
        let msg_a_id = sealed.message_id;

        // Garante que os rowids locais dos dois bancos são comprovadamente divergentes
        assert_ne!(
            msg_a_id, msg_b_id,
            "rowids locais devem ser diferentes entre os bancos"
        );

        // 3. A envia uma reação apontando para o identificador global da mensagem
        let reaction_payload = format!(
            r#"{{"v":1,"type":"reaction","targetId":"{}","emoji":"❤️"}}"#,
            global_id
        );

        let sealed_reaction = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), reaction_payload)
            .unwrap();

        p.core_b
            .decrypt_incoming(p.device_id_a.clone(), sealed_reaction.bytes.unwrap())
            .unwrap();

        // 4. Critério de aceite: a reação de A aparece na mesma mensagem nos dois bancos
        let history_a = p.core_a.list_messages(p.device_id_b.clone()).unwrap();
        let history_b = p.core_b.list_messages(p.device_id_a.clone()).unwrap();

        let target_in_a = history_a
            .iter()
            .find(|m| m.global_id.as_deref() == Some(global_id))
            .expect("mensagem alvo deve existir no banco de A");
        let target_in_b = history_b
            .iter()
            .find(|m| m.global_id.as_deref() == Some(global_id))
            .expect("mensagem alvo deve existir no banco de B");

        assert_eq!(target_in_a.id, msg_a_id);
        assert_eq!(target_in_b.id, msg_b_id);
        assert_eq!(target_in_a.reactions, vec!["❤️".to_string()]);
        assert_eq!(target_in_b.reactions, vec!["❤️".to_string()]);
    }

    #[test]
    fn resent_message_with_same_global_id_is_stored_once() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        let payload = r#"{"v":1,"type":"text","id":"resend-uuid-1","text":"oi"}"#.to_string();

        // O mesmo conteúdo sai duas vezes, cada uma recifrada com novo passo do ratchet.
        let first = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), payload.clone())
            .unwrap();
        let second = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), payload)
            .unwrap();
        let in1 = p
            .core_b
            .decrypt_incoming(p.device_id_a.clone(), first.bytes.unwrap())
            .unwrap()
            .unwrap();
        let in2 = p
            .core_b
            .decrypt_incoming(p.device_id_a.clone(), second.bytes.unwrap())
            .unwrap()
            .expect("duplicata ainda devolve o DTO para reenviar o recibo");

        assert_eq!(in1.message_id, in2.message_id);
        let history = p.core_b.list_messages(p.device_id_a.clone()).unwrap();
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn message_sent_receipt_decrypted_and_sender_list_messages_shows_delivered() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );

        // 1. Mensagem enviada pelo emissor (A) para B
        let sealed = p
            .core_a
            .seal_outgoing_text(
                p.device_id_b.clone(),
                "Mensagem com recibo de entrega".to_string(),
            )
            .unwrap();
        p.core_a.mark_message_sent(sealed.message_id).unwrap();

        // Antes do recibo, estado é Sent
        let msgs_before = p.core_a.list_messages(p.device_id_b.clone()).unwrap();
        assert_eq!(msgs_before.len(), 1);
        assert_eq!(msgs_before[0].delivery_state, DeliveryStateDto::Sent);

        // 2. B recebe e decifra a mensagem
        let incoming = p
            .core_b
            .decrypt_incoming(p.device_id_a.clone(), sealed.bytes.unwrap())
            .unwrap()
            .expect("mensagem válida deve ser decifrada por B");
        assert_eq!(incoming.body, "Mensagem com recibo de entrega");

        // 3. B gera recibo de entrega MSG_RECEIPT apontando para o identificador da mensagem
        let target_id = sealed.message_id.to_string();
        let receipt = p
            .core_b
            .seal_outgoing_receipt(p.device_id_a.clone(), target_id)
            .unwrap();
        assert!(receipt.bytes.is_some());

        // 4. A decifra o recibo recebido de B
        let receipt_incoming = p
            .core_a
            .decrypt_incoming(p.device_id_b.clone(), receipt.bytes.unwrap())
            .unwrap();
        assert!(
            receipt_incoming.is_none(),
            "MSG_RECEIPT não produz balão de mensagem"
        );

        // 5. Critério de aceite: list_messages do emissor mostra Delivered
        let msgs_after = p.core_a.list_messages(p.device_id_b.clone()).unwrap();
        assert_eq!(msgs_after.len(), 1);
        assert_eq!(msgs_after[0].delivery_state, DeliveryStateDto::Delivered);
    }

    type Seen = std::sync::Arc<std::sync::Mutex<Vec<SessionStateEventDto>>>;

    fn record_events(core: &Core) -> Seen {
        let seen: Seen = Default::default();
        let sink_seen = std::sync::Arc::clone(&seen);
        core.set_session_event_sink(Box::new(move |e| sink_seen.lock().unwrap().push(e)))
            .unwrap();
        seen
    }

    fn last_state(seen: &Seen) -> Option<SessionStateKind> {
        seen.lock().unwrap().last().expect("nenhum evento").state
    }

    /// Leva a sessão de `victim` com `sender` a `Failed` entregando envelopes
    /// adulterados até passar do limiar de §11.1. `sender` precisa já ter
    /// cadeia de envio (ter recebido ao menos uma mensagem do par).
    fn fail_session(sender: &Core, sender_peer: &[u8], victim: &Core, victim_peer: &[u8]) {
        for _ in 0..9 {
            let sealed = sender
                .seal_outgoing_text(sender_peer.to_vec(), "x".to_owned())
                .unwrap();
            let mut bytes = sealed.bytes.expect("sessão do emissor deve cifrar");
            let last = bytes.len() - 1;
            bytes[last] ^= 0xff;
            let _ = victim.decrypt_incoming(victim_peer.to_vec(), bytes);
        }
        let status = victim
            .session_status(victim_peer.to_vec())
            .unwrap()
            .unwrap();
        assert_eq!(status.state, SessionStateKind::Failed);
    }

    /// `a` manda uma mensagem a `b` para que `b` ganhe cadeia de envio.
    fn give_b_a_send_chain(p: &PairedCores) -> i64 {
        let first = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "oi".to_owned())
            .unwrap();
        p.core_b
            .decrypt_incoming(p.device_id_a.clone(), first.bytes.unwrap())
            .unwrap()
            .unwrap();
        first.message_id
    }

    #[test]
    fn session_failing_inside_decrypt_is_pushed_without_being_asked() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        let seen = record_events(&p.core_a);
        give_b_a_send_chain(&p);

        fail_session(&p.core_b, &p.device_id_a, &p.core_a, &p.device_id_b);

        assert_eq!(last_state(&seen), Some(SessionStateKind::Failed));
        assert_eq!(
            seen.lock().unwrap().last().unwrap().peer_device_id,
            p.device_id_b
        );
    }

    #[test]
    fn subscribing_replays_the_current_state() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );

        let seen = record_events(&p.core_a);

        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(last_state(&seen), Some(SessionStateKind::Established));
    }

    #[test]
    fn ensure_session_does_not_reopen_a_failed_session() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        give_b_a_send_chain(&p);
        fail_session(&p.core_b, &p.device_id_a, &p.core_a, &p.device_id_b);

        let status = p.core_a.ensure_session(p.device_id_b.clone()).unwrap();

        assert_eq!(status.state, SessionStateKind::Failed);
    }

    #[test]
    fn reset_reopens_a_failed_session_and_announces_it() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        give_b_a_send_chain(&p);
        fail_session(&p.core_b, &p.device_id_a, &p.core_a, &p.device_id_b);
        let seen = record_events(&p.core_a);
        assert_eq!(last_state(&seen), Some(SessionStateKind::Failed));

        let status = p.core_a.reset_session(p.device_id_b.clone()).unwrap();

        assert_eq!(status.state, SessionStateKind::Handshaking);
        // `core_a` inicia: a INIT nova é entregue no mesmo status.
        assert!(status.outgoing_handshake.is_some());
        assert_eq!(last_state(&seen), Some(SessionStateKind::Handshaking));
    }

    #[test]
    fn reset_leaves_a_healthy_session_alone() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        let seen = record_events(&p.core_a);

        let status = p.core_a.reset_session(p.device_id_b.clone()).unwrap();

        assert_eq!(status.state, SessionStateKind::Established);
        assert_eq!(seen.lock().unwrap().len(), 1, "só o replay da assinatura");
    }

    #[test]
    fn reset_returns_in_flight_text_to_the_queue() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        // "oi" fica `Sending` em `core_a`: cifrada, nunca marcada como enviada.
        let in_flight = give_b_a_send_chain(&p);
        fail_session(&p.core_b, &p.device_id_a, &p.core_a, &p.device_id_b);
        let state_of = |core: &Core| {
            core.list_messages(p.device_id_b.clone())
                .unwrap()
                .into_iter()
                .find(|m| m.id == in_flight)
                .unwrap()
                .delivery_state
        };
        assert_eq!(state_of(&p.core_a), DeliveryStateDto::Sending);

        p.core_a.reset_session(p.device_id_b.clone()).unwrap();

        assert_eq!(state_of(&p.core_a), DeliveryStateDto::Pending);
    }

    #[test]
    fn locking_announces_that_sessions_are_gone() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        let seen = record_events(&p.core_a);

        p.core_a.lock().unwrap();

        assert_eq!(last_state(&seen), None);
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[test]
    fn reset_without_a_session_just_opens_one() {
        let p = paired_pair();
        let seen = record_events(&p.core_a);
        assert!(seen.lock().unwrap().is_empty());

        let status = p.core_a.reset_session(p.device_id_b.clone()).unwrap();

        assert_eq!(status.state, SessionStateKind::Handshaking);
        assert_eq!(last_state(&seen), Some(SessionStateKind::Handshaking));
    }

    // --- Reabertura avisada ao par (§11.4, issue #78) ---

    /// Entrega `bytes` ao lado indicado e segue as respostas de um lado para o
    /// outro até ninguém ter mais o que mandar: o laço que o Dart faz com
    /// `receive_incoming`.
    fn pump(p: &PairedCores, mut bytes: Vec<u8>, mut to_a: bool) {
        for _ in 0..16 {
            let (core, peer) = if to_a {
                (&p.core_a, &p.device_id_b)
            } else {
                (&p.core_b, &p.device_id_a)
            };
            match core.receive_incoming(peer.clone(), bytes).unwrap().reply {
                Some(reply) => {
                    bytes = reply;
                    to_a = !to_a;
                }
                None => return,
            }
        }
        panic!("troca de sinais não terminou");
    }

    /// Escreve `body` e entrega ao par o que sair, junto com o que a fila
    /// soltar (textos devolvidos a ela por um reset) — o que o app faz com
    /// `seal_outgoing_text` e `flush_next_pending`.
    fn deliver(
        from: &Core,
        from_peer: &[u8],
        to: &Core,
        to_peer: &[u8],
        body: &str,
    ) -> Vec<String> {
        let sealed = from
            .seal_outgoing_text(from_peer.to_vec(), body.to_owned())
            .unwrap();
        let mut out: Vec<Vec<u8>> = sealed.bytes.into_iter().collect();
        while let Some(m) = from.flush_next_pending(from_peer.to_vec()).unwrap() {
            if let Some(bytes) = m.bytes {
                out.push(bytes);
            }
        }
        out.into_iter()
            .filter_map(|bytes| {
                to.receive_incoming(to_peer.to_vec(), bytes)
                    .unwrap()
                    .message
            })
            .map(|m| m.body)
            .collect()
    }

    /// Texto nas duas direções, pelo caminho que o app usa.
    fn assert_talks(p: &PairedCores) {
        let got = deliver(&p.core_a, &p.device_id_b, &p.core_b, &p.device_id_a, "oi b");
        assert!(got.iter().any(|b| b == "oi b"), "{got:?}");
        let got = deliver(&p.core_b, &p.device_id_a, &p.core_a, &p.device_id_b, "oi a");
        assert!(got.iter().any(|b| b == "oi a"), "{got:?}");
    }

    fn state(core: &Core, peer: &[u8]) -> SessionStateKind {
        core.session_status(peer.to_vec()).unwrap().unwrap().state
    }

    #[test]
    fn first_contact_through_receive_incoming_establishes_both() {
        let p = paired_pair();
        let init = p
            .core_a
            .connect_signal(p.device_id_b.clone())
            .unwrap()
            .unwrap();
        pump(&p, init, false);

        assert_eq!(
            state(&p.core_a, &p.device_id_b),
            SessionStateKind::Established
        );
        assert_eq!(
            state(&p.core_b, &p.device_id_a),
            SessionStateKind::Established
        );
        assert_talks(&p);
    }

    #[test]
    fn failed_initiator_reconnecting_alone_brings_both_back() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        give_b_a_send_chain(&p);
        fail_session(&p.core_b, &p.device_id_a, &p.core_a, &p.device_id_b);
        let seen_b = record_events(&p.core_b);

        p.core_a.reset_session(p.device_id_b.clone()).unwrap();
        let init = p
            .core_a
            .connect_signal(p.device_id_b.clone())
            .unwrap()
            .unwrap();
        pump(&p, init, false);

        assert_eq!(
            state(&p.core_a, &p.device_id_b),
            SessionStateKind::Established
        );
        assert_eq!(
            state(&p.core_b, &p.device_id_a),
            SessionStateKind::Established
        );
        let last = seen_b.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last.state, Some(SessionStateKind::Established));
        assert_eq!(
            last.generation, 1,
            "o lado que não reabriu também avisa a troca"
        );
        assert_talks(&p);
    }

    #[test]
    fn failed_responder_reconnecting_alone_brings_both_back() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        give_b_a_send_chain(&p);
        fail_session(&p.core_a, &p.device_id_b, &p.core_b, &p.device_id_a);
        let seen_a = record_events(&p.core_a);

        p.core_b.reset_session(p.device_id_a.clone()).unwrap();
        let signal = p
            .core_b
            .connect_signal(p.device_id_a.clone())
            .unwrap()
            .unwrap();
        pump(&p, signal, true);

        assert_eq!(
            state(&p.core_a, &p.device_id_b),
            SessionStateKind::Established
        );
        assert_eq!(
            state(&p.core_b, &p.device_id_a),
            SessionStateKind::Established
        );
        assert_eq!(seen_a.lock().unwrap().last().unwrap().generation, 1);
        assert_talks(&p);
    }

    #[test]
    fn initiator_restart_is_followed_by_the_peer() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        give_b_a_send_chain(&p);

        // Trancar e destrancar descarta as sessões, como reiniciar o app.
        p.core_a.lock().unwrap();
        p.core_a.unlock().unwrap();
        let init = p
            .core_a
            .connect_signal(p.device_id_b.clone())
            .unwrap()
            .unwrap();
        pump(&p, init, false);

        assert_talks(&p);
    }

    #[test]
    fn responder_restart_is_followed_by_the_peer() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        give_b_a_send_chain(&p);

        p.core_b.lock().unwrap();
        p.core_b.unlock().unwrap();
        let signal = p
            .core_b
            .connect_signal(p.device_id_a.clone())
            .unwrap()
            .unwrap();
        pump(&p, signal, true);

        assert_talks(&p);
    }

    #[test]
    fn text_written_while_renewing_waits_and_goes_out_on_the_new_session() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        give_b_a_send_chain(&p);

        p.core_b.lock().unwrap();
        p.core_b.unlock().unwrap();
        let signal = p
            .core_b
            .connect_signal(p.device_id_a.clone())
            .unwrap()
            .unwrap();
        let init = p
            .core_a
            .receive_incoming(p.device_id_b.clone(), signal)
            .unwrap()
            .reply
            .unwrap();

        // A sessão de `a` continua `Established`, mas não cifra nada agora.
        let held = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "na fila".to_owned())
            .unwrap();
        assert!(held.bytes.is_none());

        pump(&p, init, false);
        let flushed = p
            .core_a
            .flush_next_pending(p.device_id_b.clone())
            .unwrap()
            .unwrap();
        let got = p
            .core_b
            .receive_incoming(p.device_id_a.clone(), flushed.bytes.clone().unwrap())
            .unwrap();
        assert_eq!(got.message.unwrap().body, "na fila");
    }

    #[test]
    fn peer_reopening_marks_in_flight_text_unknown() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        give_b_a_send_chain(&p);
        // Cifrado e ainda não confirmado pelo transporte: fica `Sending`.
        let in_flight = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "voando".to_owned())
            .unwrap();

        p.core_b.lock().unwrap();
        p.core_b.unlock().unwrap();
        let signal = p
            .core_b
            .connect_signal(p.device_id_a.clone())
            .unwrap()
            .unwrap();
        p.core_a
            .receive_incoming(p.device_id_b.clone(), signal)
            .unwrap();

        let row = p
            .core_a
            .list_messages(p.device_id_b.clone())
            .unwrap()
            .into_iter()
            .find(|m| m.id == in_flight.message_id)
            .unwrap();
        assert_eq!(row.delivery_state, DeliveryStateDto::Unknown);
    }

    type SeenMessages = std::sync::Arc<std::sync::Mutex<Vec<MessageEventDto>>>;

    fn watch_messages(core: &Core) -> SeenMessages {
        let seen: SeenMessages = Default::default();
        let sink_seen = Arc::clone(&seen);
        core.set_message_event_sink(Box::new(move |e| sink_seen.lock().unwrap().push(e)))
            .unwrap();
        seen
    }

    #[test]
    fn sending_and_receiving_a_text_emit_added_for_the_right_peer() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        let seen_a = watch_messages(&p.core_a);
        let seen_b = watch_messages(&p.core_b);

        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "oi".to_string())
            .unwrap();
        p.core_b
            .decrypt_incoming(p.device_id_a.clone(), sealed.bytes.clone().unwrap())
            .unwrap();

        let a = seen_a.lock().unwrap();
        assert_eq!(a[0].kind, MessageEventKind::Added);
        assert_eq!(a[0].message_id, sealed.message_id);
        assert_eq!(a[0].peer_device_id, p.device_id_b);
        let b = seen_b.lock().unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].kind, MessageEventKind::Added);
        assert_eq!(b[0].peer_device_id, p.device_id_a);
    }

    #[test]
    fn get_message_returns_the_row_the_event_pointed_at() {
        let p = paired_pair();
        establish(
            &p.core_a,
            p.device_id_a.clone(),
            &p.core_b,
            p.device_id_b.clone(),
        );
        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "oi".to_string())
            .unwrap();

        let message = p.core_a.get_message(sealed.message_id).unwrap().unwrap();
        assert_eq!(message.body, "oi");
        assert!(p
            .core_a
            .get_message(sealed.message_id + 50)
            .unwrap()
            .is_none());

        p.core_a.lock().unwrap();
        assert!(matches!(
            p.core_a.get_message(sealed.message_id),
            Err(FfiError::Locked)
        ));
    }

    #[test]
    fn expiry_thread_sweeps_a_due_key_without_any_call_from_dart() {
        let p = paired_pair();
        let id_b: [u8; 16] = p.device_id_b.clone().try_into().unwrap();
        p.core_a
            .set_ephemeral_ttl(p.device_id_b.clone(), 60)
            .unwrap();
        // Criada em 1000: venceu há muito, mas a Core só descobre pela thread.
        let message_id = p
            .core_a
            .store
            .insert_incoming_message(&id_b, PacketType::MsgText, "segredo", 1000)
            .unwrap();
        // Entrada não lida vence no teto de dias a partir da criação: em 1000,
        // já venceu.

        let seen = watch_messages(&p.core_a);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if seen
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.kind == MessageEventKind::KeyExpired)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "a thread não varreu a tempo"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let events = seen.lock().unwrap();
        let expired: Vec<_> = events
            .iter()
            .filter(|e| e.kind == MessageEventKind::KeyExpired)
            .collect();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].message_id, message_id);
        assert_eq!(expired[0].peer_device_id, p.device_id_b);
    }

    #[test]
    fn mid_batch_drop_does_not_waste_ratchet_counters_for_unsent_rows() {
        let p = paired_pair();
        for i in 0..5 {
            p.core_a
                .seal_outgoing_text(p.device_id_b.clone(), format!("msg-{i}"))
                .unwrap();
        }
        let init = p
            .core_a
            .connect_signal(p.device_id_b.clone())
            .unwrap()
            .unwrap();
        pump(&p, init, false);

        // Entrega a 1ª linha; na 2ª, o envio falha no fio e volta para a fila.
        let first = p
            .core_a
            .flush_next_pending(p.device_id_b.clone())
            .unwrap()
            .unwrap();
        let recv0 = p
            .core_b
            .receive_incoming(p.device_id_a.clone(), first.bytes.unwrap())
            .unwrap()
            .message
            .unwrap();
        assert_eq!(recv0.body, "msg-0");
        p.core_a.mark_message_sent(first.message_id).unwrap();

        let second = p
            .core_a
            .flush_next_pending(p.device_id_b.clone())
            .unwrap()
            .unwrap();
        assert!(second.bytes.is_some());
        // Simula queda do transporte antes de o par receber `second`: só essa
        // linha volta a `Pending`; as 3 seguintes nunca foram seladas.
        p.core_a.requeue_message(second.message_id).unwrap();

        let pending_count = p
            .core_a
            .list_messages(p.device_id_b.clone())
            .unwrap()
            .into_iter()
            .filter(|m| m.delivery_state == DeliveryStateDto::Pending)
            .count();
        assert_eq!(pending_count, 4);

        let mut bodies = vec![recv0.body];
        while let Some(next) = p.core_a.flush_next_pending(p.device_id_b.clone()).unwrap() {
            let received = p
                .core_b
                .receive_incoming(p.device_id_a.clone(), next.bytes.unwrap())
                .unwrap()
                .message
                .unwrap();
            bodies.push(received.body);
            p.core_a.mark_message_sent(next.message_id).unwrap();
        }

        assert_eq!(bodies, vec!["msg-0", "msg-1", "msg-2", "msg-3", "msg-4"]);
        let id_a: [u8; 16] = p.device_id_a.clone().try_into().unwrap();
        let skipped = p
            .core_b
            .lock_sessions()
            .unwrap()
            .get(&id_a)
            .unwrap()
            .skipped_keys_len();
        assert_eq!(
            skipped, 1,
            "só a 1 linha perdida no fio poderia gerar chave pulada; gerou {skipped}"
        );
    }

    #[test]
    fn flush_next_pending_does_not_burn_counter_when_mark_sending_fails() {
        let p = paired_pair();
        for i in 0..2 {
            p.core_a
                .seal_outgoing_text(p.device_id_b.clone(), format!("msg-{i}"))
                .unwrap();
        }
        let init = p
            .core_a
            .connect_signal(p.device_id_b.clone())
            .unwrap()
            .unwrap();
        pump(&p, init, false);

        p.core_a.store.set_fail_mark_sending_for_test(true).unwrap();
        let err = p.core_a.flush_next_pending(p.device_id_b.clone());
        assert_eq!(err, Err(FfiError::StoreFailure));
        p.core_a
            .store
            .set_fail_mark_sending_for_test(false)
            .unwrap();

        let mut bodies = Vec::new();
        while let Some(next) = p.core_a.flush_next_pending(p.device_id_b.clone()).unwrap() {
            let received = p
                .core_b
                .receive_incoming(p.device_id_a.clone(), next.bytes.unwrap())
                .unwrap()
                .message
                .unwrap();
            bodies.push(received.body);
            p.core_a.mark_message_sent(next.message_id).unwrap();
        }

        assert_eq!(bodies, vec!["msg-0", "msg-1"]);
        let id_a: [u8; 16] = p.device_id_a.clone().try_into().unwrap();
        let skipped = p
            .core_b
            .lock_sessions()
            .unwrap()
            .get(&id_a)
            .unwrap()
            .skipped_keys_len();
        assert_eq!(
            skipped, 0,
            "falha de banco não deve queimar contador do ratchet"
        );
    }

    #[test]
    fn seal_outgoing_text_does_not_burn_counter_when_mark_sending_fails() {
        let p = paired_pair();
        let init = p
            .core_a
            .connect_signal(p.device_id_b.clone())
            .unwrap()
            .unwrap();
        pump(&p, init, false);

        p.core_a.store.set_fail_mark_sending_for_test(true).unwrap();
        let sealed = p
            .core_a
            .seal_outgoing_text(p.device_id_b.clone(), "falhou no banco".to_string())
            .unwrap();
        assert!(sealed.bytes.is_none());
        p.core_a
            .store
            .set_fail_mark_sending_for_test(false)
            .unwrap();

        let flushed = p
            .core_a
            .flush_next_pending(p.device_id_b.clone())
            .unwrap()
            .unwrap();
        let received = p
            .core_b
            .receive_incoming(p.device_id_a.clone(), flushed.bytes.unwrap())
            .unwrap()
            .message
            .unwrap();
        assert_eq!(received.body, "falhou no banco");

        let id_a: [u8; 16] = p.device_id_a.clone().try_into().unwrap();
        let skipped = p
            .core_b
            .lock_sessions()
            .unwrap()
            .get(&id_a)
            .unwrap()
            .skipped_keys_len();
        assert_eq!(
            skipped, 0,
            "falha de banco em seal_outgoing_text não deve queimar contador"
        );
    }

    #[test]
    fn expiry_thread_waits_while_locked_and_sweeps_after_unlock() {
        let p = paired_pair();
        let id_b: [u8; 16] = p.device_id_b.clone().try_into().unwrap();
        p.core_a
            .set_ephemeral_ttl(p.device_id_b.clone(), 60)
            .unwrap();
        p.core_a
            .store
            .insert_incoming_message(&id_b, PacketType::MsgText, "segredo", 1000)
            .unwrap();
        p.core_a.lock().unwrap();
        // A thread sobe já com o banco trancado: não pode varrer nem girar.
        let seen = watch_messages(&p.core_a);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(seen.lock().unwrap().is_empty());

        p.core_a.unlock().unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !seen
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.kind == MessageEventKind::KeyExpired)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "a thread não retomou depois do desbloqueio"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
