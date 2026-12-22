//! Retomada de transferências depois de bloqueio ou reinício e os prazos que
//! encerram as que pararam — `docs/protocol.md` §7.5 e §7.7 item 5, D15, D28.
//!
//! Fica fora de `ffi/transfer.rs` porque é um ciclo de vida à parte: o handle
//! em memória é descartável, e tudo aqui reconstrói ou encerra uma
//! transferência a partir do que sobrou em disco (linha no banco, `.staging`
//! do receptor, cópia cifrada do emissor em `outgoing/`).
//!
//! Duas regras atravessam o arquivo. Um handle só entra no mapa com a Core
//! destrancada e a linha ainda no banco ([`Core::install_handle`]): a
//! reconstrução lê o arquivo inteiro fora de qualquer trava, e nesse meio-tempo
//! a Core pode trancar ou a transferência acabar. E uma transferência só é
//! destruída por um defeito que não se resolve sozinho (arquivo sumido,
//! adulterado ou cortado, manifesto ilegível); uma falha de E/S fica para a
//! próxima retomada, que o teto de retenção limita.

use std::collections::HashSet;

use crate::ffi::core::Core;
use crate::ffi::error::FfiError;
use crate::ffi::transfer::{to_device_id, OFFER_RESPONSE_TIMEOUT_SECS};
use crate::ffi::transfer_handles::{can_seal_now, Claim, OutgoingHandle, TransferHandle};
use crate::ffi::transfer_notices::seal_notice;
use crate::ffi::types::{ResumedDirectionDto, ResumedTransferDto};
use viska_proto::crypto::identity::DEVICE_ID_LEN;
use viska_proto::file::manifest::{Manifest, FILE_ID_LEN};
use viska_proto::file::outgoing;
use viska_proto::file::staging;
use viska_proto::file::transfer::{self, FileFeedback, ReceiveTransfer, TRANSFER_SECRET_LEN};
use viska_proto::store::transfers::{Direction, EndNotice, StoredTransfer};
use viska_proto::wire::packet_type::PacketType;
use viska_proto::wire::transport::Transport;

/// Teto de retenção de uma transferência em repouso (§7.5, D28): passado isto
/// desde a criação, a linha, o `transfer_secret`, o `.staging` e a cópia em
/// `outgoing/` são apagados mesmo sem conclusão. Limita por quanto tempo uma
/// apreensão do aparelho destrancado expõe uma transferência parada.
pub(super) const TRANSFER_RETENTION_SECS: i64 = 7 * 24 * 60 * 60;

/// Resultado de garantir um handle em memória para uma linha.
enum Rebuild {
    /// O handle está no mapa.
    Ready,
    /// A transferência não tinha como continuar e foi encerrada.
    Ended,
    /// Falha passageira, ou a Core trancou: fica para a próxima retomada.
    Later,
}

/// Defeito que nenhuma retomada futura conserta: o conteúdo em disco não é
/// mais o desta transferência.
fn is_lost_for_good(err: &viska_proto::Error) -> bool {
    matches!(
        err,
        viska_proto::Error::AeadFailure | viska_proto::Error::MerkleMismatch
    )
}

/// Por que uma transferência persistida foi encerrada sem completar.
#[derive(Debug, Clone, Copy)]
enum Ending {
    /// Oferta de arquivo sem resposta dentro de [`OFFER_RESPONSE_TIMEOUT_SECS`].
    OfferExpired,
    /// Passou de [`TRANSFER_RETENTION_SECS`].
    RetentionCeiling,
    /// A cópia de envio ou o `.staging` não serve mais.
    Unresumable,
}

impl Core {
    /// Aplica os prazos das transferências persistidas: a oferta de arquivo sem
    /// resposta em [`OFFER_RESPONSE_TIMEOUT_SECS`] expira (§7.7 item 5) e
    /// qualquer transferência com mais de [`TRANSFER_RETENTION_SECS`] some
    /// (§7.5). Só lê do banco as linhas vencidas, e nunca o segredo delas.
    pub(super) fn enforce_transfer_deadlines(&self) -> Result<(), FfiError> {
        self.enforce_transfer_deadlines_at(viska_proto::util::time::unix_seconds() as i64)
    }

    pub(super) fn enforce_transfer_deadlines_at(&self, now: i64) -> Result<(), FfiError> {
        let due = self.store.list_due_file_transfers(
            now.saturating_sub(TRANSFER_RETENTION_SECS),
            now.saturating_sub(OFFER_RESPONSE_TIMEOUT_SECS),
        )?;
        // Uma falha não pode custar o prazo das demais: todas são tentadas, e as
        // que falharem continuam no banco para a próxima chamada repetir.
        let mut first_error = None;
        if let Err(e) = self.store.delete_expired_transfer_tombstones(now) {
            first_error = Some(e.into());
        }
        for transfer in due {
            let ending = if transfer.offer_expired {
                Ending::OfferExpired
            } else {
                Ending::RetentionCeiling
            };
            let outcome = self.drop_transfer(
                &transfer.file_id,
                &transfer.contact_device_id,
                transfer.direction,
                ending,
            );
            if let Err(e) = outcome {
                first_error.get_or_insert(e);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Apaga `.staging` e cópias de envio sem linha no banco: sobras de um
    /// processo que morreu no meio. Só em `open`/`unlock`, quando nenhum
    /// `start_send` pode estar gravando uma cópia cuja linha ainda não existe;
    /// no resto do tempo, quem encerra uma transferência apaga os arquivos dela.
    pub(super) fn sweep_transfer_files(&self) -> Result<(), FfiError> {
        let active: HashSet<_> = self
            .store
            .list_active_file_transfer_ids()?
            .into_iter()
            .collect();
        staging::sweep_orphaned(&self.staging_dir, &active)?;
        staging::sweep_orphaned(&self.outgoing_dir, &active)?;
        Ok(())
    }

    /// Encerra uma transferência que não vai mais andar: marca a mensagem
    /// conforme o motivo (a de recebimento sempre como falha), descarta o handle, apaga a linha (o que destrói
    /// a chave, D15) e os arquivos.
    fn drop_transfer(
        &self,
        file_id: &[u8; FILE_ID_LEN],
        contact: &[u8; DEVICE_ID_LEN],
        direction: Direction,
        ending: Ending,
    ) -> Result<(), FfiError> {
        // A mensagem vem antes, como em `handle_incoming_file_reject`: se a
        // escrita falhar, a linha continua e a próxima chamada repete tudo.
        match (direction, ending) {
            (Direction::Sending, Ending::OfferExpired) => self
                .store
                .mark_message_expired_by_file_id(file_id, contact)?,
            (Direction::Sending, Ending::RetentionCeiling | Ending::Unresumable) => self
                .store
                .mark_message_failed_by_file_id(file_id, contact)?,
            (Direction::Receiving, _) => self
                .store
                .mark_received_message_failed_by_file_id(file_id, contact)?,
        };
        // No teto de retenção o par desiste sozinho pelo mesmo prazo; em qualquer
        // outro fim ele continuaria até lá, então fica a lápide (§7.8).
        let notice = match (ending, direction) {
            (Ending::RetentionCeiling, _) => return self.end_transfer(file_id),
            (_, Direction::Sending) => EndNotice::Cancel,
            (_, Direction::Receiving) => EndNotice::Reject,
        };
        self.retire_transfer(file_id, notice)
    }

    /// Geração atual da sessão com o contato, 0 sem sessão.
    fn session_generation(&self, contact: &[u8; DEVICE_ID_LEN]) -> Result<u32, FfiError> {
        Ok(self
            .lock_sessions()?
            .get(contact)
            .map_or(0, |session| session.generation()))
    }

    fn drop_stored(&self, stored: &StoredTransfer, ending: Ending) -> Result<(), FfiError> {
        self.drop_transfer(
            &stored.file_id,
            &stored.contact_device_id,
            stored.direction,
            ending,
        )
    }

    /// Reconstrói e devolve as transferências com o contato que podem continuar
    /// (§7.5). Chamar quando a sessão com ele chega a `Established`, inclusive
    /// depois de trocada por outra (§11.4), e quando o canal reconecta: pode ser
    /// chamada quantas vezes for, pois um handle que já está em memória fica como
    /// está. Enquanto uma sessão candidata segura o envio (§11.4), devolve vazio:
    /// a oferta selada agora sairia pela sessão que o par acabou de perder.
    ///
    /// Um envio cuja cópia em `outgoing/` sumiu, foi cortada ou não bate mais
    /// com a raiz é encerrado como falha. Um recebimento cujo `.staging` sumiu
    /// ou não autentica é encerrado e volta como `Abandoned`, com o
    /// `FILE_REJECT` que avisa o emissor. Uma falha passageira só pula aquela
    /// transferência nesta chamada. Um envio sem resposta volta com
    /// `needs_offer`, porque o `FILE_METADATA` original pode ter se perdido com
    /// a sessão anterior.
    pub fn resume_transfers(
        &self,
        peer_device_id: Vec<u8>,
    ) -> Result<Vec<ResumedTransferDto>, FfiError> {
        self.ensure_not_locked()?;
        let device_id = to_device_id(peer_device_id)?;
        // Declarado antes do lock de sessões, de propósito: é solto depois dele.
        let _publish = self.publish_on_exit(device_id);
        if !self
            .lock_sessions()?
            .get(&device_id)
            .is_some_and(can_seal_now)
        {
            return Ok(Vec::new());
        }
        // Melhor esforço: retomar algo vencido só para descartá-lo depois seria
        // reler o arquivo à toa, mas um prazo que falhe agora volta na próxima.
        let _ = self.enforce_transfer_deadlines();

        let mut resumed = Vec::new();
        for direction in [Direction::Sending, Direction::Receiving] {
            for stored in self
                .store
                .list_file_transfers_for_contact(&device_id, direction)?
            {
                // Cada transferência é independente: uma linha que falhe agora
                // não pode segurar as outras do contato até o próximo evento.
                if let Ok(Some(dto)) = self.resume_one(&device_id, &stored) {
                    resumed.push(dto);
                }
            }
        }
        Ok(resumed)
    }

    fn resume_one(
        &self,
        device_id: &[u8; DEVICE_ID_LEN],
        stored: &StoredTransfer,
    ) -> Result<Option<ResumedTransferDto>, FfiError> {
        let Ok(manifest) = Manifest::decode(&stored.manifest_cbor) else {
            self.drop_stored(stored, Ending::Unresumable)?;
            return Ok(None);
        };
        match stored.direction {
            Direction::Sending => {
                // `start_send` grava a mensagem antes da linha; uma linha sem
                // mensagem mandaria um arquivo que a pessoa não vê na conversa.
                let Some(message_id) = self
                    .store
                    .outgoing_message_id_by_file_id(&stored.file_id, device_id)?
                else {
                    self.drop_stored(stored, Ending::Unresumable)?;
                    return Ok(None);
                };
                match self.ensure_send_handle(stored, &manifest)? {
                    Rebuild::Ready => {}
                    // O receptor ainda tem a linha e mandaria `FILE_FEEDBACK` até o
                    // teto de retenção; o `FILE_CANCEL` de §7.8 o encerra.
                    Rebuild::Ended => {
                        return Ok(self.abandoned(device_id, &stored.file_id, EndNotice::Cancel))
                    }
                    Rebuild::Later => return Ok(None),
                }
                self.store
                    .reopen_failed_message_by_file_id(&stored.file_id, device_id)?;
                Ok(Some(ResumedTransferDto {
                    file_id: stored.file_id.to_vec(),
                    direction: ResumedDirectionDto::Send,
                    needs_offer: !stored.answered,
                    sealed_notice: None,
                    message_id: Some(message_id),
                }))
            }
            Direction::Receiving => match self.ensure_receive_handle(stored, manifest)? {
                Rebuild::Ready => Ok(Some(ResumedTransferDto {
                    file_id: stored.file_id.to_vec(),
                    direction: ResumedDirectionDto::Receive,
                    needs_offer: false,
                    sealed_notice: None,
                    message_id: None,
                })),
                // O emissor ainda tem a linha e tentaria retomar até o teto de
                // retenção; o `FILE_REJECT` de §7.7 o encerra.
                Rebuild::Ended => Ok(self.abandoned(device_id, &stored.file_id, EndNotice::Reject)),
                Rebuild::Later => Ok(None),
            },
        }
    }

    /// Transferência que a retomada encerrou, com o aviso ao par já selado.
    /// Sem sessão para selar agora, `None`: a lápide repete o aviso quando o
    /// par voltar a agir sobre ela (§7.8).
    fn abandoned(
        &self,
        device_id: &[u8; DEVICE_ID_LEN],
        file_id: &[u8; FILE_ID_LEN],
        notice: EndNotice,
    ) -> Option<ResumedTransferDto> {
        let mut sessions = self.lock_sessions().ok()?;
        let sealed = seal_notice(sessions.get_mut(device_id)?, file_id, notice)?;
        Some(ResumedTransferDto {
            file_id: file_id.to_vec(),
            direction: ResumedDirectionDto::Abandoned,
            needs_offer: false,
            sealed_notice: Some(sealed),
            message_id: None,
        })
    }

    /// O `FILE_METADATA` de um envio retomado cuja oferta ainda não teve
    /// resposta, selado na sessão atual com o mesmo `file_id`, segredo e
    /// manifesto. `None` se não há mais o que oferecer (a oferta foi
    /// respondida, a transferência acabou ou não é um envio para este contato)
    /// ou se a sessão não cifra agora.
    pub fn seal_resumed_offer(
        &self,
        peer_device_id: Vec<u8>,
        file_id: Vec<u8>,
    ) -> Result<Option<Vec<u8>>, FfiError> {
        self.ensure_not_locked()?;
        let device_id = to_device_id(peer_device_id)?;
        let file_id: [u8; FILE_ID_LEN] = file_id.try_into().map_err(|_| FfiError::Internal)?;
        // Declarado antes do lock de sessões, de propósito: é solto depois dele.
        let _publish = self.publish_on_exit(device_id);
        let Some(stored) = self.store.find_file_transfer(&file_id)? else {
            return Ok(None);
        };
        if stored.direction != Direction::Sending
            || stored.contact_device_id != device_id
            || stored.answered
        {
            return Ok(None);
        }
        let manifest = Manifest::decode(&stored.manifest_cbor)?;
        let sealed = self.reseal_metadata(&device_id, &stored, &manifest)?;
        if sealed.is_some() {
            self.store.mark_file_transfer_offered(&file_id)?;
        }
        Ok(sealed)
    }

    /// Garante um `SendTransfer` em memória para `stored`, lido da cópia em
    /// `outgoing/` depois de conferida a raiz.
    fn ensure_send_handle(
        &self,
        stored: &StoredTransfer,
        manifest: &Manifest,
    ) -> Result<Rebuild, FfiError> {
        let generation = self.session_generation(&stored.contact_device_id)?;
        self.rebuild(stored, &self.outgoing_dir, || {
            // Conferir a raiz relê a cópia inteira, fora de qualquer trava.
            let reader = outgoing::open_outgoing_copy(
                &self.outgoing_dir,
                manifest,
                &stored.transfer_secret,
            )?;
            Ok(TransferHandle::Send(OutgoingHandle::new(
                manifest.clone(),
                stored.kind,
                &stored.transfer_secret,
                reader,
                generation,
                stored.answered,
            )))
        })
    }

    /// Garante um `ReceiveTransfer` em memória para `stored`, retomado do
    /// `.staging`.
    fn ensure_receive_handle(
        &self,
        stored: &StoredTransfer,
        manifest: Manifest,
    ) -> Result<Rebuild, FfiError> {
        self.rebuild(stored, &self.staging_dir, || {
            let receive = ReceiveTransfer::resume(
                manifest,
                stored.kind,
                &stored.transfer_secret,
                &self.staging_dir,
            )?;
            Ok(TransferHandle::Receive(receive))
        })
    }

    /// O roteiro comum das duas reconstruções. A reserva cobre a leitura do
    /// arquivo e, no recebimento, o corte do staging em `ReceiveTransfer::resume`:
    /// uma segunda reconstrução, ou o `finish` concorrente, cortaria páginas que
    /// o outro está usando. Arquivo sumido ou que não autentica encerra a
    /// transferência; qualquer outra falha fica para a próxima retomada.
    fn rebuild(
        &self,
        stored: &StoredTransfer,
        dir: &std::path::Path,
        open: impl FnOnce() -> viska_proto::Result<TransferHandle>,
    ) -> Result<Rebuild, FfiError> {
        let claim = match self.claim_for_rebuild(stored.file_id)? {
            Claim::Live => return Ok(Rebuild::Ready),
            Claim::Busy => return Ok(Rebuild::Later),
            Claim::Claimed(guard) => guard,
        };
        // `stored` vem de uma listagem anterior: a transferência pode ter
        // acabado (um `finish` concluído) entre a listagem e a reserva, e o
        // staging que sumiu por isso não é um staging perdido.
        if !self.store.file_transfer_exists(&stored.file_id)? {
            return Ok(Rebuild::Later);
        }
        if !staging::staging_path(dir, &stored.file_id).exists() {
            self.drop_stored(stored, Ending::Unresumable)?;
            return Ok(Rebuild::Ended);
        }
        let handle = match open() {
            Ok(handle) => handle,
            Err(err) if is_lost_for_good(&err) => {
                self.drop_stored(stored, Ending::Unresumable)?;
                return Ok(Rebuild::Ended);
            }
            Err(_) => return Ok(Rebuild::Later),
        };
        Ok(
            if self.install_handle(stored.file_id, handle, Some(claim))? {
                Rebuild::Ready
            } else {
                Rebuild::Later
            },
        )
    }

    /// Sela de novo o `FILE_METADATA` de um envio, com o mesmo `file_id`,
    /// segredo e manifesto. `None` se a sessão deixou de poder cifrar desde a
    /// checagem.
    fn reseal_metadata(
        &self,
        device_id: &[u8; DEVICE_ID_LEN],
        stored: &StoredTransfer,
        manifest: &Manifest,
    ) -> Result<Option<Vec<u8>>, FfiError> {
        // Um segredo com outro tamanho seria uma linha corrompida, que nenhum
        // `FILE_METADATA` válido produziria.
        let secret: zeroize::Zeroizing<[u8; TRANSFER_SECRET_LEN]> = zeroize::Zeroizing::new(
            stored
                .transfer_secret
                .as_slice()
                .try_into()
                .map_err(|_| FfiError::Internal)?,
        );
        let body = transfer::encode_metadata_body(stored.kind, &secret, manifest)?;
        let mut sessions = self.lock_sessions()?;
        let Some(session) = sessions.get_mut(device_id).filter(|s| can_seal_now(s)) else {
            return Ok(None);
        };
        Ok(Some(session.encrypt_outgoing(
            PacketType::FileMetadata,
            body,
            Transport::DataChannel,
        )?))
    }

    /// Entrega um `FILE_FEEDBACK` ao envio em memória. Se o receptor está atrás
    /// do emissor numa sessão nova, monta um emissor novo a partir da cópia e
    /// deixa o feedback guiá-lo: o receptor que retomou do staging pode ter
    /// perdido o fim de um bloco que já tinha confirmado (blocos da LAN não
    /// fecham em página, §7.5), e `SendTransfer` só anda para a frente. Na
    /// mesma sessão, um receptor nunca volta: um feedback que pareça atrás é
    /// só um atrasado, ultrapassado por outro já processado.
    pub(super) fn ingest_send_feedback(
        &self,
        stored: &StoredTransfer,
        manifest: &Manifest,
        feedback: &FileFeedback,
    ) -> Result<(), FfiError> {
        let generation = self.session_generation(&stored.contact_device_id)?;
        {
            let mut transfers = self.lock_transfers()?;
            let Some(TransferHandle::Send(send)) = transfers.get_mut(&stored.file_id) else {
                return Ok(());
            };
            send.answered = true;
            let behind = feedback.first_incomplete_block() < send.transfer.current_block();
            if !behind || send.generation == generation {
                send.transfer.ingest_feedback(feedback)?;
                // Um feedback em dia fixa a geração: daqui em diante, só um
                // receptor que reabriu de novo faz o envio voltar.
                if !behind {
                    send.generation = generation;
                }
                return Ok(());
            }
        }
        // Fora da trava: pular os blocos que o receptor ainda tem decifra a
        // cópia até eles. A cópia já teve a raiz conferida ao entrar em memória,
        // e cada página continua autenticada pelo AEAD.
        let reader =
            outgoing::read_outgoing_copy(&self.outgoing_dir, manifest, &stored.transfer_secret)?;
        let mut rewound = OutgoingHandle::new(
            manifest.clone(),
            stored.kind,
            &stored.transfer_secret,
            reader,
            generation,
            true,
        );
        rewound.transfer.ingest_feedback(feedback)?;

        let mut transfers = self.lock_transfers()?;
        if self.is_locked() {
            return Ok(());
        }
        // Só troca se o handle continuar adiante e ainda não tiver recuado nesta
        // sessão: outro feedback pode ter feito isso enquanto este era montado.
        if let Some(TransferHandle::Send(send)) = transfers.get_mut(&stored.file_id) {
            if send.generation != generation
                && send.transfer.current_block() > rewound.transfer.current_block()
            {
                *send = rewound;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::transfer::tests::{
        established_pair, fid, open_core, pair_with_pending_offer, state_of, write_temp_file,
        EstablishedPair,
    };
    use crate::ffi::types::{DeliveryStateDto, SendFileStartedDto, SessionStateKind};
    use crate::ffi::FfiError;

    fn created_at(core: &Core, file_id: &[u8]) -> i64 {
        core.store
            .find_file_transfer(&fid(file_id))
            .unwrap()
            .unwrap()
            .created_at_unix_secs
    }

    fn outgoing_copy_exists(core: &Core, file_id: &[u8]) -> bool {
        staging::staging_path(&core.outgoing_dir, &fid(file_id)).exists()
    }

    #[test]
    fn unanswered_offer_expires_exactly_at_the_deadline() {
        let dir_src = tempfile::tempdir().unwrap();
        let (pair, started) = pair_with_pending_offer(&dir_src);
        let sent_at = created_at(&pair.core_a, &started.file_id);

        pair.core_a
            .enforce_transfer_deadlines_at(sent_at + OFFER_RESPONSE_TIMEOUT_SECS - 1)
            .unwrap();
        assert!(pair
            .core_a
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_some());

        pair.core_a
            .enforce_transfer_deadlines_at(sent_at + OFFER_RESPONSE_TIMEOUT_SECS)
            .unwrap();
        assert!(pair
            .core_a
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_none());
        assert_eq!(
            pair.core_a
                .next_outgoing_wire_chunk(started.file_id.clone())
                .unwrap(),
            None
        );
        assert!(!outgoing_copy_exists(&pair.core_a, &started.file_id));
        let timeline = pair.core_a.list_messages(pair.device_id_b.clone()).unwrap();
        assert_eq!(timeline[0].delivery_state, DeliveryStateDto::Expired);

        // O fim tardio do bombeamento no Dart não apaga o estado final.
        pair.core_a.mark_message_sent(started.message_id).unwrap();
        let timeline = pair.core_a.list_messages(pair.device_id_b.clone()).unwrap();
        assert_eq!(timeline[0].delivery_state, DeliveryStateDto::Expired);
    }

    #[test]
    fn first_feedback_ends_the_offer_deadline() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let src_path = write_temp_file(&dir_src, "aceito.bin", &vec![7u8; 4_000]);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), src_path, false)
            .unwrap();
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), started.sealed_metadata.clone())
            .unwrap();
        let sent_at = created_at(&pair.core_a, &started.file_id);

        let feedback = pair
            .core_b
            .file_feedback(pair.device_id_a.clone(), started.file_id.clone())
            .unwrap();
        pair.core_a
            .decrypt_incoming(pair.device_id_b.clone(), feedback)
            .unwrap();

        assert!(
            pair.core_a
                .store
                .find_file_transfer(&fid(&started.file_id))
                .unwrap()
                .unwrap()
                .answered
        );
        pair.core_a
            .enforce_transfer_deadlines_at(sent_at + TRANSFER_RETENTION_SECS - 1)
            .unwrap();
        assert!(pair
            .core_a
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_some());
    }

    #[test]
    fn feedback_from_another_contact_does_not_answer_the_offer() {
        let dir_src = tempfile::tempdir().unwrap();
        let (pair, started) = pair_with_pending_offer(&dir_src);
        let body = FileFeedback {
            file_id: fid(&started.file_id),
            block_index: 0,
            symbols_received: 0,
            blocks_completed: vec![false],
        }
        .encode();

        pair.core_a
            .handle_incoming_file_feedback([0xEE; DEVICE_ID_LEN], &body)
            .unwrap();

        assert!(
            !pair
                .core_a
                .store
                .find_file_transfer(&fid(&started.file_id))
                .unwrap()
                .unwrap()
                .answered
        );
    }

    #[test]
    fn rejected_or_cancelled_offer_leaves_nothing_behind() {
        let dir_src = tempfile::tempdir().unwrap();
        let (pair, started) = pair_with_pending_offer(&dir_src);
        let sealed = pair
            .core_b
            .reject_file_offer(started.file_id.clone())
            .unwrap()
            .unwrap();
        pair.core_a
            .decrypt_incoming(pair.device_id_b.clone(), sealed)
            .unwrap();
        assert!(pair
            .core_a
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_none());
        assert!(!outgoing_copy_exists(&pair.core_a, &started.file_id));

        let src_path = write_temp_file(&dir_src, "cancelado.bin", &vec![1u8; 4_000]);
        let second = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), src_path, false)
            .unwrap();
        assert!(outgoing_copy_exists(&pair.core_a, &second.file_id));
        pair.core_a.cancel_transfer(second.file_id.clone()).unwrap();
        assert!(pair
            .core_a
            .store
            .find_file_transfer(&fid(&second.file_id))
            .unwrap()
            .is_none());
        assert!(!outgoing_copy_exists(&pair.core_a, &second.file_id));
    }

    #[test]
    fn offer_deadline_survives_lock_and_unlock() {
        let dir_src = tempfile::tempdir().unwrap();
        let (pair, started) = pair_with_pending_offer(&dir_src);
        let sent_at = created_at(&pair.core_a, &started.file_id);

        pair.core_a.lock().unwrap();
        pair.core_a.unlock().unwrap();

        assert!(pair
            .core_a
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_some());
        pair.core_a
            .enforce_transfer_deadlines_at(sent_at + OFFER_RESPONSE_TIMEOUT_SECS)
            .unwrap();
        assert!(pair
            .core_a
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_none());
        let timeline = pair.core_a.list_messages(pair.device_id_b.clone()).unwrap();
        assert_eq!(timeline[0].delivery_state, DeliveryStateDto::Expired);
    }

    #[test]
    fn deadlines_are_retried_after_a_store_failure() {
        let dir_src = tempfile::tempdir().unwrap();
        let pair = established_pair();
        let mut ids = Vec::new();
        for name in ["a.bin", "b.bin"] {
            let path = write_temp_file(&dir_src, name, &vec![3u8; 2_000]);
            let started = pair
                .core_a
                .start_send_file(pair.device_id_b.clone(), path, false)
                .unwrap();
            ids.push(started.file_id);
        }
        let sent_at = created_at(&pair.core_a, &ids[0]);
        pair.core_a.store.close().unwrap();

        assert!(pair
            .core_a
            .enforce_transfer_deadlines_at(sent_at + OFFER_RESPONSE_TIMEOUT_SECS)
            .is_err());

        pair.core_a.unlock().unwrap();
        pair.core_a
            .enforce_transfer_deadlines_at(sent_at + OFFER_RESPONSE_TIMEOUT_SECS + 10)
            .unwrap();
        assert!(ids.iter().all(|id| pair
            .core_a
            .store
            .find_file_transfer(&fid(id))
            .unwrap()
            .is_none()));
    }

    // --- Retomada depois de bloqueio ou reinício (§7.5, issue #82) ---

    /// Lado da transferência num `EstablishedPair`: o `Core` e o identificador
    /// pelo qual ele chama o outro.
    fn side(pair: &EstablishedPair, a: bool) -> (&Core, Vec<u8>) {
        if a {
            (&pair.core_a, pair.device_id_b.clone())
        } else {
            (&pair.core_b, pair.device_id_a.clone())
        }
    }

    /// Religa a sessão depois de um lado trancar (ou reabrir) o app, pelo
    /// caminho de §11.4 que o app usa: o lado que perdeu a sessão anuncia ao
    /// conectar, as respostas vão e voltam, e um texto em cada sentido promove
    /// a candidata e dá cadeia de envio aos dois.
    fn reconnect(pair: &EstablishedPair, restarted_is_a: bool) {
        let (restarted, restarted_peer) = side(pair, restarted_is_a);
        let mut bytes = restarted
            .connect_signal(restarted_peer)
            .unwrap()
            .expect("sem sessão, o lado anuncia");
        let mut to_a = !restarted_is_a;
        for _ in 0..16 {
            let (core, peer) = side(pair, to_a);
            match core.receive_incoming(peer, bytes).unwrap().reply {
                Some(reply) => {
                    bytes = reply;
                    to_a = !to_a;
                }
                None => break,
            }
        }
        for from_a in [true, false, true] {
            let (from, from_peer) = side(pair, from_a);
            let (to, to_peer) = side(pair, !from_a);
            let mut out: Vec<Vec<u8>> = from
                .seal_outgoing_text(from_peer.clone(), "oi".to_owned())
                .unwrap()
                .bytes
                .into_iter()
                .collect();
            while let Some(m) = from.flush_next_pending(from_peer.clone()).unwrap() {
                if let Some(bytes) = m.bytes {
                    out.push(bytes);
                }
            }
            for bytes in out {
                to.receive_incoming(to_peer.clone(), bytes).unwrap();
            }
        }
        for a in [true, false] {
            let (core, peer) = side(pair, a);
            let status = core.session_status(peer).unwrap().unwrap();
            assert_eq!(status.state, SessionStateKind::Established);
        }
    }

    /// O laço que o Dart faz: bombeia os símbolos do emissor (A) até ele parar
    /// e devolve um `FILE_FEEDBACK` do receptor (B), até B ter `blocks` blocos.
    fn drive(pair: &EstablishedPair, file_id: &[u8], blocks: u32) {
        for _ in 0..10_000 {
            let progress = pair
                .core_b
                .transfer_progress(file_id.to_vec())
                .unwrap()
                .unwrap();
            if progress.blocks_done >= blocks {
                return;
            }
            while let Some(chunk) = pair
                .core_a
                .next_outgoing_wire_chunk(file_id.to_vec())
                .unwrap()
            {
                pair.core_b.ingest_incoming_wire_bytes(chunk).unwrap();
            }
            let feedback = pair
                .core_b
                .file_feedback(pair.device_id_a.clone(), file_id.to_vec())
                .unwrap();
            pair.core_a
                .receive_incoming(pair.device_id_b.clone(), feedback)
                .unwrap();
        }
        panic!("a transferência não avançou");
    }

    /// Termina o recebimento em B, entrega o `FILE_COMPLETE` a A e devolve o
    /// que B gravou.
    fn finish(pair: &EstablishedPair, file_id: &[u8], dir_dst: &tempfile::TempDir) -> Vec<u8> {
        let total = pair
            .core_b
            .transfer_progress(file_id.to_vec())
            .unwrap()
            .unwrap()
            .total_blocks;
        drive(pair, file_id, total);
        let dst = dir_dst.path().join("recebido.bin");
        let complete = pair
            .core_b
            .finish_receive_file(
                pair.device_id_a.clone(),
                file_id.to_vec(),
                dst.to_str().unwrap().to_owned(),
            )
            .unwrap();
        pair.core_a
            .receive_incoming(pair.device_id_b.clone(), complete.unwrap())
            .unwrap();
        std::fs::read(dst).unwrap()
    }

    /// Dois blocos no DataChannel (D6): um de 16 MiB, que vai inteiro a disco
    /// no receptor, e um curto no fim.
    fn two_block_file() -> Vec<u8> {
        (0..(16 * 1024 * 1024 + 4096))
            .map(|i: u32| (i % 251) as u8)
            .collect()
    }

    fn start_two_block_send(
        pair: &EstablishedPair,
        dir_src: &tempfile::TempDir,
    ) -> (SendFileStartedDto, Vec<u8>) {
        let original = two_block_file();
        let path = write_temp_file(dir_src, "grande.bin", &original);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), started.sealed_metadata.clone())
            .unwrap();
        (started, original)
    }

    fn assert_sender_clean(pair: &EstablishedPair, file_id: &[u8]) {
        assert!(pair
            .core_a
            .store
            .find_file_transfer(&fid(file_id))
            .unwrap()
            .is_none());
        assert!(!outgoing_copy_exists(&pair.core_a, file_id));
        assert!(pair
            .core_a
            .transfer_progress(file_id.to_vec())
            .unwrap()
            .is_none());
    }

    #[test]
    fn send_survives_sender_lock_and_unlock() {
        let pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (started, original) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);

        pair.core_a.lock().unwrap();
        pair.core_a.unlock().unwrap();
        assert!(pair
            .core_a
            .transfer_progress(started.file_id.clone())
            .unwrap()
            .is_none());
        assert_eq!(
            state_of(&pair, started.message_id),
            DeliveryStateDto::Pending
        );
        reconnect(&pair, true);

        let resumed = pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();
        assert_eq!(
            resumed,
            vec![ResumedTransferDto {
                file_id: started.file_id.clone(),
                direction: ResumedDirectionDto::Send,
                needs_offer: false,
                sealed_notice: None,
                message_id: Some(started.message_id),
            }],
            "a oferta já respondida não é reenviada"
        );
        let receiving = pair
            .core_b
            .resume_transfers(pair.device_id_a.clone())
            .unwrap();
        assert_eq!(receiving[0].direction, ResumedDirectionDto::Receive);

        assert_eq!(finish(&pair, &started.file_id, &dir_dst), original);
        assert_sender_clean(&pair, &started.file_id);
    }

    #[test]
    fn receive_survives_receiver_lock_and_unlock() {
        let pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (started, original) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);

        pair.core_b.lock().unwrap();
        pair.core_b.unlock().unwrap();
        reconnect(&pair, false);

        let resumed = pair
            .core_b
            .resume_transfers(pair.device_id_a.clone())
            .unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].direction, ResumedDirectionDto::Receive);
        let progress = pair
            .core_b
            .transfer_progress(started.file_id.clone())
            .unwrap()
            .unwrap();
        assert_eq!(
            progress.blocks_done, 1,
            "o bloco gravado no staging não volta a ser pedido"
        );
        pair.core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();

        assert_eq!(finish(&pair, &started.file_id, &dir_dst), original);
        assert_sender_clean(&pair, &started.file_id);
    }

    #[test]
    fn receive_survives_receiver_restart() {
        let mut pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (started, original) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);

        pair.core_b = open_core(&pair._dir_b);
        reconnect(&pair, false);

        pair.core_b
            .resume_transfers(pair.device_id_a.clone())
            .unwrap();
        let progress = pair
            .core_b
            .transfer_progress(started.file_id.clone())
            .unwrap()
            .unwrap();
        assert_eq!(progress.blocks_done, 1);
        pair.core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();

        assert_eq!(finish(&pair, &started.file_id, &dir_dst), original);
        assert_sender_clean(&pair, &started.file_id);
    }

    #[test]
    fn unanswered_offer_is_resent_after_sender_restart_and_completes() {
        let mut pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let original: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        let path = write_temp_file(&dir_src, "perdida.bin", &original);
        // O `FILE_METADATA` nunca chega a B: o app de A fecha antes.
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();

        pair.core_a = open_core(&pair._dir_a);
        assert_eq!(
            state_of(&pair, started.message_id),
            DeliveryStateDto::Pending
        );
        reconnect(&pair, true);

        let resumed = pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();
        assert!(resumed[0].needs_offer, "oferta sem resposta é reenviada");
        let offer = pair
            .core_a
            .seal_resumed_offer(pair.device_id_b.clone(), started.file_id.clone())
            .unwrap()
            .unwrap();
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), offer)
            .unwrap();

        // Uma segunda oferta selada é ignorada por B, que já a conhece.
        let again = pair
            .core_a
            .seal_resumed_offer(pair.device_id_b.clone(), started.file_id.clone())
            .unwrap()
            .unwrap();
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), again)
            .unwrap();
        assert_eq!(
            pair.core_b.list_active_file_transfer_ids().unwrap(),
            vec![started.file_id.clone()]
        );

        assert_eq!(finish(&pair, &started.file_id, &dir_dst), original);
        assert_sender_clean(&pair, &started.file_id);
        let after = pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();
        assert!(after.is_empty());
    }

    #[test]
    fn resume_is_idempotent_and_keeps_live_handles() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);
        let before = pair
            .core_a
            .transfer_progress(started.file_id.clone())
            .unwrap()
            .unwrap();

        let first = pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();
        let second = pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();

        assert_eq!(first, second);
        assert_eq!(
            pair.core_a
                .transfer_progress(started.file_id.clone())
                .unwrap()
                .unwrap(),
            before
        );
    }

    #[test]
    fn resume_without_an_established_session_does_nothing() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "a.bin", &[1u8; 3_000]);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        pair.core_a.lock().unwrap();
        pair.core_a.unlock().unwrap();

        assert!(pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap()
            .is_empty());
        assert!(pair
            .core_a
            .transfer_progress(started.file_id.clone())
            .unwrap()
            .is_none());
        assert!(pair
            .core_a
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_some());
    }

    #[test]
    fn resume_while_locked_is_refused() {
        let pair = established_pair();
        pair.core_a.lock().unwrap();
        assert!(matches!(
            pair.core_a.resume_transfers(pair.device_id_b.clone()),
            Err(FfiError::Locked)
        ));
    }

    #[test]
    fn tampered_outgoing_copy_fails_the_send_on_resume() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "a.bin", &[9u8; 100_000]);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        pair.core_a.lock().unwrap();
        let copy = staging::staging_path(&pair.core_a.outgoing_dir, &fid(&started.file_id));
        let mut bytes = std::fs::read(&copy).unwrap();
        bytes[50] ^= 1;
        std::fs::write(&copy, bytes).unwrap();
        pair.core_a.unlock().unwrap();
        reconnect(&pair, true);

        let resumed = pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].direction, ResumedDirectionDto::Abandoned);
        assert!(resumed[0].sealed_notice.is_some());
        assert_eq!(
            state_of(&pair, started.message_id),
            DeliveryStateDto::Failed
        );
        assert_sender_clean(&pair, &started.file_id);
    }

    #[test]
    fn a_receive_that_cannot_resume_tells_the_sender_to_stop() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        pair.core_b.lock().unwrap();
        std::fs::remove_file(staging::staging_path(
            &pair.core_b.staging_dir,
            &fid(&started.file_id),
        ))
        .unwrap();
        pair.core_b.unlock().unwrap();
        reconnect(&pair, false);

        let resumed = pair
            .core_b
            .resume_transfers(pair.device_id_a.clone())
            .unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].direction, ResumedDirectionDto::Abandoned);
        assert!(pair
            .core_b
            .list_active_file_transfer_ids()
            .unwrap()
            .is_empty());
        assert_eq!(
            received_message(&pair).delivery_state,
            DeliveryStateDto::Failed
        );

        let notice = resumed[0].sealed_notice.clone().unwrap();
        pair.core_a
            .decrypt_incoming(pair.device_id_b.clone(), notice)
            .unwrap();
        assert_sender_clean(&pair, &started.file_id);
        assert_eq!(
            state_of(&pair, started.message_id),
            DeliveryStateDto::Rejected
        );
    }

    #[test]
    fn a_late_feedback_in_the_same_session_does_not_rewind_the_sender() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        // Um feedback de antes de o bloco 0 completar, entregue depois.
        let early = pair
            .core_b
            .file_feedback(pair.device_id_a.clone(), started.file_id.clone())
            .unwrap();
        drive(&pair, &started.file_id, 1);
        assert_eq!(
            pair.core_a
                .transfer_progress(started.file_id.clone())
                .unwrap()
                .unwrap()
                .blocks_done,
            1
        );

        pair.core_a
            .receive_incoming(pair.device_id_b.clone(), early)
            .unwrap();

        assert_eq!(
            pair.core_a
                .transfer_progress(started.file_id.clone())
                .unwrap()
                .unwrap()
                .blocks_done,
            1
        );
    }

    #[test]
    fn progress_reports_whether_the_offer_still_awaits_an_answer() {
        let dir_src = tempfile::tempdir().unwrap();
        let (pair, started) = pair_with_pending_offer(&dir_src);
        assert!(
            pair.core_a
                .transfer_progress(started.file_id.clone())
                .unwrap()
                .unwrap()
                .awaiting_answer
        );

        pair.core_b
            .accept_file_offer(started.file_id.clone())
            .unwrap();
        let feedback = pair
            .core_b
            .file_feedback(pair.device_id_a.clone(), started.file_id.clone())
            .unwrap();
        pair.core_a
            .decrypt_incoming(pair.device_id_b.clone(), feedback)
            .unwrap();

        assert!(
            !pair
                .core_a
                .transfer_progress(started.file_id.clone())
                .unwrap()
                .unwrap()
                .awaiting_answer
        );
        assert!(
            !pair
                .core_b
                .transfer_progress(started.file_id)
                .unwrap()
                .unwrap()
                .awaiting_answer
        );
    }

    #[test]
    fn seal_resumed_offer_only_seals_an_unanswered_send_of_that_contact() {
        let dir_src = tempfile::tempdir().unwrap();
        let (pair, started) = pair_with_pending_offer(&dir_src);
        assert!(pair
            .core_a
            .seal_resumed_offer(pair.device_id_b.clone(), started.file_id.clone())
            .unwrap()
            .is_some());
        assert!(pair
            .core_a
            .seal_resumed_offer(vec![0xEE; 16], started.file_id.clone())
            .unwrap()
            .is_none());
        assert!(pair
            .core_a
            .seal_resumed_offer(pair.device_id_b.clone(), vec![0x11; 16])
            .unwrap()
            .is_none());

        pair.core_b
            .accept_file_offer(started.file_id.clone())
            .unwrap();
        let feedback = pair
            .core_b
            .file_feedback(pair.device_id_a.clone(), started.file_id.clone())
            .unwrap();
        pair.core_a
            .decrypt_incoming(pair.device_id_b.clone(), feedback)
            .unwrap();

        assert!(pair
            .core_a
            .seal_resumed_offer(pair.device_id_b.clone(), started.file_id)
            .unwrap()
            .is_none());
    }

    #[test]
    fn transfers_past_the_retention_ceiling_are_dropped_on_both_sides() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);
        let staging_b = staging::staging_path(&pair.core_b.staging_dir, &fid(&started.file_id));
        assert!(staging_b.exists());

        for core in [&pair.core_a, &pair.core_b] {
            let created = created_at(core, &started.file_id);
            core.enforce_transfer_deadlines_at(created + TRANSFER_RETENTION_SECS - 1)
                .unwrap();
            assert!(core
                .store
                .find_file_transfer(&fid(&started.file_id))
                .unwrap()
                .is_some());
            core.enforce_transfer_deadlines_at(created + TRANSFER_RETENTION_SECS)
                .unwrap();
            assert!(core
                .store
                .find_file_transfer(&fid(&started.file_id))
                .unwrap()
                .is_none());
        }
        assert_sender_clean(&pair, &started.file_id);
        assert!(!staging_b.exists());
        assert!(pair
            .core_b
            .transfer_progress(started.file_id.clone())
            .unwrap()
            .is_none());
        assert_eq!(
            state_of(&pair, started.message_id),
            DeliveryStateDto::Failed
        );
    }

    #[test]
    fn reopening_core_keeps_a_resumable_send_pending() {
        let mut pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "a.bin", &[2u8; 3_000]);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        // O bombeamento caiu e o Dart marcou falha; a retomada desfaz.
        pair.core_a.mark_message_failed(started.message_id).unwrap();

        pair.core_a = open_core(&pair._dir_a);
        assert_eq!(
            state_of(&pair, started.message_id),
            DeliveryStateDto::Failed
        );
        assert!(outgoing_copy_exists(&pair.core_a, &started.file_id));
        reconnect(&pair, true);
        pair.core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();
        assert_eq!(
            state_of(&pair, started.message_id),
            DeliveryStateDto::Pending
        );
    }

    #[test]
    fn start_send_without_session_leaves_no_copy_behind() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "a.bin", &[2u8; 3_000]);
        pair.core_a.lock_sessions().unwrap().clear();

        assert!(pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .is_err());
        let leftovers = std::fs::read_dir(&pair.core_a.outgoing_dir)
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(leftovers, 0);
    }

    /// LAN: blocos de 65535 × 1024 B não fecham em página, então o receptor que
    /// retoma pode voltar a um bloco que já tinha confirmado enquanto o emissor,
    /// que não trancou, segue adiante. Aqui o corte da página é forçado.
    #[test]
    fn sender_rewinds_when_the_receiver_resumes_behind_it() {
        let pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (started, original) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);
        assert_eq!(
            pair.core_a
                .transfer_progress(started.file_id.clone())
                .unwrap()
                .unwrap()
                .blocks_done,
            1
        );

        pair.core_b.lock().unwrap();
        // Tira a última página inteira do bloco 0, como se ela tivesse ficado só
        // na RAM do receptor.
        let path = staging::staging_path(&pair.core_b.staging_dir, &fid(&started.file_id));
        let len = std::fs::metadata(&path).unwrap().len();
        let page = (staging::PAGE_LEN + 40) as u64;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(len - page)
            .unwrap();
        pair.core_b.unlock().unwrap();
        reconnect(&pair, false);

        pair.core_b
            .resume_transfers(pair.device_id_a.clone())
            .unwrap();
        assert_eq!(
            pair.core_b
                .transfer_progress(started.file_id.clone())
                .unwrap()
                .unwrap()
                .blocks_done,
            0
        );
        pair.core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();

        assert_eq!(finish(&pair, &started.file_id, &dir_dst), original);
        assert_sender_clean(&pair, &started.file_id);
    }

    #[test]
    fn deadlines_never_sweep_a_copy_whose_row_does_not_exist_yet() {
        let pair = established_pair();
        std::fs::create_dir_all(&pair.core_a.outgoing_dir).unwrap();
        // O que `start_send` deixa em disco enquanto copia, antes de inserir a linha.
        let in_progress = staging::staging_path(&pair.core_a.outgoing_dir, &[0xAB; FILE_ID_LEN]);
        std::fs::write(&in_progress, b"pagina").unwrap();

        pair.core_a.enforce_transfer_deadlines().unwrap();
        pair.core_a.list_messages(pair.device_id_b.clone()).unwrap();
        assert!(in_progress.exists());

        // Só a abertura do cofre, quando nenhum envio pode estar copiando, varre.
        pair.core_a.lock().unwrap();
        pair.core_a.unlock().unwrap();
        assert!(!in_progress.exists());
    }

    /// Um handle já pronto para a Core de `pair.core_a`, montado a partir da
    /// linha e da cópia do envio `started`.
    fn rebuilt_send(pair: &EstablishedPair, started: &SendFileStartedDto) -> TransferHandle {
        let stored = pair
            .core_a
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .unwrap();
        let manifest = Manifest::decode(&stored.manifest_cbor).unwrap();
        let reader = outgoing::open_outgoing_copy(
            &pair.core_a.outgoing_dir,
            &manifest,
            &stored.transfer_secret,
        )
        .unwrap();
        TransferHandle::Send(OutgoingHandle::new(
            manifest,
            stored.kind,
            &stored.transfer_secret,
            reader,
            0,
            false,
        ))
    }

    #[test]
    fn a_handle_rebuilt_across_a_lock_is_not_installed() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "a.bin", &[4u8; 3_000]);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        let handle = rebuilt_send(&pair, &started);

        pair.core_a.lock().unwrap();

        assert!(!pair
            .core_a
            .install_handle(fid(&started.file_id), handle, None)
            .unwrap());
        assert!(pair.core_a.lock_transfers().unwrap().is_empty());
    }

    #[test]
    fn a_handle_for_a_transfer_that_ended_meanwhile_is_not_installed() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "a.bin", &[4u8; 3_000]);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        let handle = rebuilt_send(&pair, &started);

        pair.core_a
            .cancel_transfer(started.file_id.clone())
            .unwrap();

        assert!(!pair
            .core_a
            .install_handle(fid(&started.file_id), handle, None)
            .unwrap());
        assert!(pair
            .core_a
            .transfer_progress(started.file_id.clone())
            .unwrap()
            .is_none());
    }

    #[test]
    fn one_unresumable_send_does_not_hold_back_the_others() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let mut started = Vec::new();
        for name in ["a.bin", "b.bin"] {
            let path = write_temp_file(&dir_src, name, &[5u8; 3_000]);
            started.push(
                pair.core_a
                    .start_send_file(pair.device_id_b.clone(), path, false)
                    .unwrap(),
            );
        }
        pair.core_a.lock().unwrap();
        std::fs::remove_file(staging::staging_path(
            &pair.core_a.outgoing_dir,
            &fid(&started[0].file_id),
        ))
        .unwrap();
        pair.core_a.unlock().unwrap();
        reconnect(&pair, true);

        let resumed = pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();

        let directions: Vec<_> = resumed
            .iter()
            .map(|r| (r.file_id.clone(), r.direction))
            .collect();
        assert_eq!(
            directions,
            vec![
                (started[0].file_id.clone(), ResumedDirectionDto::Abandoned),
                (started[1].file_id.clone(), ResumedDirectionDto::Send),
            ]
        );
        assert_eq!(
            state_of(&pair, started[0].message_id),
            DeliveryStateDto::Failed
        );
    }

    #[test]
    fn pumping_calls_refuse_while_locked_instead_of_looking_finished() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "a.bin", &[6u8; 3_000]);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();

        pair.core_a.lock().unwrap();

        assert!(matches!(
            pair.core_a
                .next_outgoing_wire_chunk(started.file_id.clone()),
            Err(FfiError::Locked)
        ));
        assert!(matches!(
            pair.core_a.transfer_progress(started.file_id),
            Err(FfiError::Locked)
        ));
    }

    #[test]
    fn concurrent_resumes_of_one_receive_leave_the_staging_intact() {
        let pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (started, original) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);
        pair.core_b.lock().unwrap();
        pair.core_b.unlock().unwrap();
        reconnect(&pair, false);

        // Evento de sessão e canal novo pedem a mesma retomada ao mesmo tempo.
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    pair.core_b
                        .resume_transfers(pair.device_id_a.clone())
                        .unwrap()
                });
            }
        });
        pair.core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();

        assert_eq!(finish(&pair, &started.file_id, &dir_dst), original);
        assert_sender_clean(&pair, &started.file_id);
    }

    #[test]
    fn a_rebuild_never_runs_while_the_file_id_is_claimed() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        let file_id = fid(&started.file_id);
        let staging = staging::staging_path(&pair.core_b.staging_dir, &file_id);

        // `finish_receive` em andamento: o handle saiu do mapa e o id está reservado.
        let (handle, claim) = pair.core_b.take_for_finish(file_id).unwrap().unwrap();
        let before = std::fs::metadata(&staging).unwrap().len();
        let resumed = pair
            .core_b
            .resume_transfers(pair.device_id_a.clone())
            .unwrap();

        assert!(resumed.is_empty(), "a retomada espera quem está terminando");
        assert_eq!(std::fs::metadata(&staging).unwrap().len(), before);
        drop(claim);
        drop(handle);
        assert_eq!(
            pair.core_b
                .resume_transfers(pair.device_id_a.clone())
                .unwrap()
                .len(),
            1
        );
    }

    /// `/dev/full` abre para escrita e falha em toda escrita: é o disco cheio no
    /// meio da decifragem para o destino, depois de o handle sair do mapa.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_finish_that_fails_writing_keeps_a_complete_handle_for_another_try() {
        let pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let original: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        let path = write_temp_file(&dir_src, "a.bin", &original);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), started.sealed_metadata)
            .unwrap();
        drive(&pair, &started.file_id, 1);

        assert!(pair
            .core_b
            .finish_receive_file(
                pair.device_id_a.clone(),
                started.file_id.clone(),
                "/dev/full".to_owned()
            )
            .is_err());

        let progress = pair
            .core_b
            .transfer_progress(started.file_id.clone())
            .unwrap()
            .unwrap();
        assert!(progress.is_complete, "o handle volta ao mapa, completo");
        assert!(pair.core_b.transfer_claims.lock().unwrap().is_empty());
        assert!(pair
            .core_b
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_some());
        assert_eq!(
            finish(&pair, &started.file_id, &dir_dst),
            original,
            "só decifra de novo"
        );
        assert_sender_clean(&pair, &started.file_id);
    }

    #[test]
    fn a_receive_is_only_finished_as_the_kind_it_was_offered_as() {
        let pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let path = write_temp_file(&dir_src, "a.bin", &[3u8; 5_000]);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), started.sealed_metadata)
            .unwrap();
        drive(&pair, &started.file_id, 1);

        let as_audio = dir_dst.path().join("nota.viska-audio");
        assert!(pair
            .core_b
            .finish_receive_audio(
                pair.device_id_a.clone(),
                started.file_id.clone(),
                as_audio.to_str().unwrap().to_owned()
            )
            .is_err());

        assert!(
            pair.core_b
                .transfer_progress(started.file_id.clone())
                .unwrap()
                .unwrap()
                .is_complete
        );
        assert_eq!(finish(&pair, &started.file_id, &dir_dst), vec![3u8; 5_000]);
    }

    #[test]
    fn a_resume_working_from_a_stale_row_does_not_reject_a_finished_receive() {
        let pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let path = write_temp_file(&dir_src, "a.bin", &[5u8; 5_000]);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), started.sealed_metadata)
            .unwrap();
        drive(&pair, &started.file_id, 1);
        // A retomada listou a linha antes de o recebimento terminar.
        let stale = pair
            .core_b
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .unwrap();
        let dst = dir_dst.path().join("a.bin");
        pair.core_b
            .finish_receive_file(
                pair.device_id_a.clone(),
                started.file_id.clone(),
                dst.to_str().unwrap().to_owned(),
            )
            .unwrap();

        let device_a: [u8; DEVICE_ID_LEN] = pair.device_id_a.clone().try_into().unwrap();
        assert!(pair.core_b.resume_one(&device_a, &stale).unwrap().is_none());
    }

    #[test]
    fn a_committed_file_survives_a_file_complete_that_cannot_be_sealed() {
        let pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let original: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        let path = write_temp_file(&dir_src, "a.bin", &original);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), started.sealed_metadata)
            .unwrap();
        drive(&pair, &started.file_id, 1);
        pair.core_b.lock_sessions().unwrap().clear();

        let dst = dir_dst.path().join("recebido.bin");
        let sealed = pair
            .core_b
            .finish_receive_file(
                pair.device_id_a.clone(),
                started.file_id.clone(),
                dst.to_str().unwrap().to_owned(),
            )
            .unwrap();

        assert!(sealed.is_none(), "sem sessão, o aviso se perde");
        assert_eq!(std::fs::read(dst).unwrap(), original, "mas o arquivo fica");
        assert!(pair
            .core_b
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_none());
    }

    /// Verificação simples, sequencial: a corrida que `install_handle` evita
    /// (reserva e handle ao mesmo tempo) não se reproduz sem threads. O que
    /// isto prova é que a reserva some com o handle no mapa e que
    /// `take_for_finish` consegue reservar de novo sem disparar o `debug_assert`.
    #[test]
    fn a_rebuild_leaves_no_claim_behind_once_the_handle_is_in() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);
        pair.core_b.lock().unwrap();
        pair.core_b.unlock().unwrap();
        reconnect(&pair, false);

        pair.core_b
            .resume_transfers(pair.device_id_a.clone())
            .unwrap();

        assert!(pair.core_b.transfer_claims.lock().unwrap().is_empty());
        let (handle, claim) = pair
            .core_b
            .take_for_finish(fid(&started.file_id))
            .unwrap()
            .unwrap();
        drop(claim);
        drop(handle);
    }

    #[test]
    fn an_in_step_feedback_pins_the_generation_against_later_late_ones() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        let early = pair
            .core_b
            .file_feedback(pair.device_id_a.clone(), started.file_id.clone())
            .unwrap();
        drive(&pair, &started.file_id, 1);
        // A sessão de A troca (o par reabriu) sem que B fique para trás.
        if let Some(TransferHandle::Send(send)) = pair
            .core_a
            .lock_transfers()
            .unwrap()
            .get_mut(&fid(&started.file_id))
        {
            send.generation = u32::MAX;
        }
        let in_step = pair
            .core_b
            .file_feedback(pair.device_id_a.clone(), started.file_id.clone())
            .unwrap();
        pair.core_a
            .receive_incoming(pair.device_id_b.clone(), in_step)
            .unwrap();

        pair.core_a
            .receive_incoming(pair.device_id_b.clone(), early)
            .unwrap();

        assert_eq!(
            pair.core_a
                .transfer_progress(started.file_id.clone())
                .unwrap()
                .unwrap()
                .blocks_done,
            1
        );
    }

    /// Dois `Core` só pareados, sem nenhum handshake: o estado de quem enfileira
    /// um envio antes de o contato estar alcançável.
    fn paired_without_session() -> (tempfile::TempDir, Core, Vec<u8>) {
        let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (core_a, core_b) = (open_core(&dir_a), open_core(&dir_b));
        let contact_b = core_a.pair_from_qr(core_b.my_qr_payload(), None).unwrap();
        (dir_a, core_a, contact_b.device_id)
    }

    #[test]
    fn queued_send_without_session_leaves_row_copy_and_pending_message_but_no_handle() {
        let (_dir, core, peer) = paired_without_session();
        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "fila.bin", &[1u8; 3_000]);

        let queued = core
            .queue_send_file(peer.clone(), path.clone(), false)
            .unwrap();

        let row = core
            .store
            .find_file_transfer(&fid(&queued.file_id))
            .unwrap()
            .unwrap();
        assert!(!row.answered);
        assert!(outgoing_copy_exists(&core, &queued.file_id));
        assert!(core
            .transfer_progress(queued.file_id.clone())
            .unwrap()
            .is_none());
        let timeline = core.list_messages(peer).unwrap();
        assert_eq!(timeline[0].delivery_state, DeliveryStateDto::Pending);
        assert_eq!(timeline[0].id, queued.message_id);
        // O original pode sumir: a cópia cifrada é o que será enviado.
        std::fs::remove_file(path).unwrap();
        assert!(outgoing_copy_exists(&core, &queued.file_id));
    }

    #[test]
    fn queued_file_is_offered_by_resume_after_restart_and_completes() {
        let mut pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let original: Vec<u8> = (0..30_000u32).map(|i| (i % 251) as u8).collect();
        let path = write_temp_file(&dir_src, "enfileirado.bin", &original);
        let queued = pair
            .core_a
            .queue_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();

        pair.core_a = open_core(&pair._dir_a);
        reconnect(&pair, true);
        let resumed = pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0].needs_offer, "nenhuma oferta saiu ainda");
        assert_eq!(resumed[0].message_id, Some(queued.message_id));

        let offer = pair
            .core_a
            .seal_resumed_offer(pair.device_id_b.clone(), queued.file_id.clone())
            .unwrap()
            .expect("a sessão cifra");
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), offer)
            .unwrap();

        assert_eq!(finish(&pair, &queued.file_id, &dir_dst), original);
        assert_sender_clean(&pair, &queued.file_id);
    }

    #[test]
    fn queue_refuses_beyond_the_cap_without_leaving_a_copy() {
        let (_dir, core, peer) = paired_without_session();
        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "a.bin", b"x");
        for _ in 0..crate::ffi::transfer::MAX_QUEUED_TRANSFERS {
            core.queue_send_file(peer.clone(), path.clone(), false)
                .unwrap();
        }
        let before = std::fs::read_dir(&core.outgoing_dir).unwrap().count();

        assert_eq!(
            core.queue_send_file(peer.clone(), path, false),
            Err(FfiError::QueueFull)
        );

        assert_eq!(
            std::fs::read_dir(&core.outgoing_dir).unwrap().count(),
            before
        );
        assert_eq!(
            core.list_messages(peer).unwrap().len(),
            crate::ffi::transfer::MAX_QUEUED_TRANSFERS
        );
    }

    #[test]
    fn queue_with_missing_source_fails_and_leaves_nothing() {
        let (_dir, core, peer) = paired_without_session();

        assert_eq!(
            core.queue_send_file(peer.clone(), "/nao/existe/arquivo.bin".to_owned(), false),
            Err(FfiError::Internal)
        );

        assert!(core.list_messages(peer).unwrap().is_empty());
    }

    #[test]
    fn queued_voice_note_expires_after_the_offer_deadline() {
        let (_dir, core, peer) = paired_without_session();
        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "voz.bin", &[5u8; 2_000]);
        let queued = core.queue_send_audio(peer.clone(), path, false).unwrap();
        let queued_at = created_at(&core, &queued.file_id);

        core.enforce_transfer_deadlines_at(queued_at + OFFER_RESPONSE_TIMEOUT_SECS + 1)
            .unwrap();

        assert!(core
            .store
            .find_file_transfer(&fid(&queued.file_id))
            .unwrap()
            .is_none());
        assert!(!outgoing_copy_exists(&core, &queued.file_id));
        assert_eq!(
            core.list_messages(peer).unwrap()[0].delivery_state,
            DeliveryStateDto::Expired
        );
    }

    #[test]
    fn cancel_queued_file_removes_state_emits_removed_and_sends_no_offer_when_session_connects() {
        let mut pair = established_pair();
        // Simula ausência de sessão (reinício antes do handshake).
        pair.core_a = open_core(&pair._dir_a);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_seen = std::sync::Arc::clone(&seen);
        pair.core_a
            .set_message_event_sink(Box::new(move |e| sink_seen.lock().unwrap().push(e)))
            .unwrap();

        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "cancelar.bin", &[3u8; 4_000]);
        let queued = pair
            .core_a
            .queue_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        assert!(outgoing_copy_exists(&pair.core_a, &queued.file_id));
        assert!(
            pair.core_a
                .get_message(queued.message_id)
                .unwrap()
                .unwrap()
                .can_cancel_queued
        );
        assert!(pair.core_a.list_messages(pair.device_id_b.clone()).unwrap()[0].can_cancel_queued);

        let cancelled = pair
            .core_a
            .cancel_queued_transfer(queued.message_id)
            .unwrap();
        assert_eq!(cancelled, Some(queued.file_id.clone()));

        assert!(pair
            .core_a
            .store
            .find_file_transfer(&fid(&queued.file_id))
            .unwrap()
            .is_none());
        assert!(!outgoing_copy_exists(&pair.core_a, &queued.file_id));
        assert!(pair
            .core_a
            .list_messages(pair.device_id_b.clone())
            .unwrap()
            .is_empty());

        let events = seen.lock().unwrap();
        assert_eq!(
            events.last().map(|e| (e.message_id, e.kind)),
            Some((
                queued.message_id,
                crate::ffi::types::MessageEventKind::Removed
            ))
        );
        drop(events);

        // Ao estabelecer a sessão depois do cancelamento, nenhuma oferta sai.
        reconnect(&pair, true);
        let resumed = pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();
        assert!(resumed.is_empty());
        assert_eq!(
            pair.core_a
                .seal_resumed_offer(pair.device_id_b.clone(), queued.file_id)
                .unwrap(),
            None
        );
    }

    #[test]
    fn cancel_queued_voice_note_removes_copy_and_frees_queue_slot() {
        let (_dir, core, peer) = paired_without_session();
        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "voz.viska-audio", &[9u8; 1_024]);

        let mut queued_ids = Vec::new();
        for _ in 0..crate::ffi::transfer::MAX_QUEUED_TRANSFERS {
            queued_ids.push(
                core.queue_send_audio(peer.clone(), path.clone(), false)
                    .unwrap(),
            );
        }
        assert_eq!(
            core.queue_send_audio(peer.clone(), path.clone(), false),
            Err(FfiError::QueueFull)
        );

        let first = &queued_ids[0];
        let cancelled = core.cancel_queued_transfer(first.message_id).unwrap();
        assert_eq!(cancelled, Some(first.file_id.clone()));
        assert!(!outgoing_copy_exists(&core, &first.file_id));
        assert!(core
            .store
            .find_file_transfer(&fid(&first.file_id))
            .unwrap()
            .is_none());
        assert_eq!(
            core.list_messages(peer.clone()).unwrap().len(),
            crate::ffi::transfer::MAX_QUEUED_TRANSFERS - 1
        );

        // Vaga liberada: um novo enfileiramento volta a ser aceito.
        core.queue_send_audio(peer, path, false).unwrap();
    }

    #[test]
    fn cancel_queued_transfer_refuses_offered_or_active_transfers_and_locked_core() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "enviado.bin", &[2u8; 2_000]);

        // 1. Envio iniciado com sessão (`offered = true` + handle ativo) não é cancelado.
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path.clone(), false)
            .unwrap();
        assert!(
            !pair
                .core_a
                .get_message(started.message_id)
                .unwrap()
                .unwrap()
                .can_cancel_queued
        );
        assert_eq!(
            pair.core_a
                .cancel_queued_transfer(started.message_id)
                .unwrap(),
            None
        );
        assert!(pair
            .core_a
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_some());

        // Mesmo depois de trancar e destrancar (sem handle em RAM), `offered` segue verdadeiro.
        pair.core_a.lock().unwrap();
        assert_eq!(
            pair.core_a.cancel_queued_transfer(started.message_id),
            Err(FfiError::Locked)
        );
        pair.core_a.unlock().unwrap();
        assert!(
            !pair
                .core_a
                .get_message(started.message_id)
                .unwrap()
                .unwrap()
                .can_cancel_queued
        );
        assert_eq!(
            pair.core_a
                .cancel_queued_transfer(started.message_id)
                .unwrap(),
            None
        );

        // 2. Item enfileirado retomado (`resume_transfers` instalou handle em RAM) não é cancelado.
        let queued = pair
            .core_a
            .queue_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        assert!(
            pair.core_a
                .get_message(queued.message_id)
                .unwrap()
                .unwrap()
                .can_cancel_queued
        );
        reconnect(&pair, true);
        let resumed = pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();
        assert!(resumed.iter().any(|r| r.file_id == queued.file_id));
        assert!(
            !pair
                .core_a
                .get_message(queued.message_id)
                .unwrap()
                .unwrap()
                .can_cancel_queued
        );
        assert_eq!(
            pair.core_a
                .cancel_queued_transfer(queued.message_id)
                .unwrap(),
            None
        );
        assert!(pair
            .core_a
            .store
            .find_file_transfer(&fid(&queued.file_id))
            .unwrap()
            .is_some());

        // 3. ID desconhecido é no-op silencioso.
        assert_eq!(pair.core_a.cancel_queued_transfer(999_999).unwrap(), None);
    }

    // --- Fim de um lado só (§7.8) ---

    type SeenEvents = std::sync::Arc<std::sync::Mutex<Vec<crate::ffi::types::TransferEventDto>>>;

    fn watch_events(core: &Core) -> SeenEvents {
        let seen: SeenEvents = Default::default();
        let sink_seen = std::sync::Arc::clone(&seen);
        core.set_transfer_event_sink(Box::new(move |e| sink_seen.lock().unwrap().push(e)))
            .unwrap();
        seen
    }

    /// Os `NoticeReady` vistos desde a última chamada, esvaziando a lista.
    fn take_notice_requests(seen: &SeenEvents) -> Vec<crate::ffi::types::TransferEventDto> {
        let mut seen = seen.lock().unwrap();
        let (notices, _): (Vec<_>, Vec<_>) = seen
            .drain(..)
            .partition(|e| e.kind == crate::ffi::types::TransferEventKind::NoticeReady);
        notices
    }

    /// O que o Dart faz com `NoticeReady`: sela o aviso e o entrega ao par.
    fn deliver_notice(
        from: &Core,
        to: &Core,
        to_peer: Vec<u8>,
        request: &crate::ffi::types::TransferEventDto,
    ) {
        let sealed = from
            .seal_end_notice(request.peer_device_id.clone(), request.file_id.clone())
            .unwrap()
            .expect("com sessão, a lápide sela o aviso");
        to.decrypt_incoming(to_peer, sealed).unwrap();
    }

    fn assert_receiver_clean(pair: &EstablishedPair, file_id: &[u8]) {
        assert!(pair
            .core_b
            .store
            .find_file_transfer(&fid(file_id))
            .unwrap()
            .is_none());
        assert!(!staging::staging_path(&pair.core_b.staging_dir, &fid(file_id)).exists());
        assert!(pair
            .core_b
            .transfer_progress(file_id.to_vec())
            .unwrap()
            .is_none());
        assert!(pair
            .core_b
            .resume_transfers(pair.device_id_a.clone())
            .unwrap()
            .is_empty());
    }

    /// Esquece os pedidos de aviso já feitos, como se o intervalo entre eles
    /// tivesse passado.
    fn forget_notice_requests(core: &Core) {
        core.notice_requests.lock().unwrap().clear();
    }

    #[test]
    fn a_lost_file_complete_is_repeated_when_the_sender_resumes() {
        let pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let path = write_temp_file(&dir_src, "a.bin", &[5u8; 20_000]);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), started.sealed_metadata.clone())
            .unwrap();
        drive(&pair, &started.file_id, 1);
        let dst = dir_dst.path().join("a.bin");
        let lost = pair
            .core_b
            .finish_receive_file(
                pair.device_id_a.clone(),
                started.file_id.clone(),
                dst.to_str().unwrap().to_owned(),
            )
            .unwrap();
        assert!(
            lost.is_some(),
            "o FILE_COMPLETE foi selado, e se perde no caminho"
        );
        pair.core_a.lock().unwrap();
        pair.core_a.unlock().unwrap();
        reconnect(&pair, true);
        let seen = watch_events(&pair.core_b);

        assert_eq!(
            pair.core_a
                .resume_transfers(pair.device_id_b.clone())
                .unwrap()
                .len(),
            1
        );
        let mut symbols = 0;
        while let Some(chunk) = pair
            .core_a
            .next_outgoing_wire_chunk(started.file_id.clone())
            .unwrap()
        {
            assert!(pair
                .core_b
                .ingest_incoming_wire_bytes(chunk)
                .unwrap()
                .is_none());
            symbols += 1;
        }
        assert!(symbols > 1);
        let requests = take_notice_requests(&seen);
        assert_eq!(requests.len(), 1, "uma rajada de símbolos pede um aviso só");
        assert_eq!(requests[0].peer_device_id, pair.device_id_a);
        deliver_notice(
            &pair.core_b,
            &pair.core_a,
            pair.device_id_b.clone(),
            &requests[0],
        );

        assert_sender_clean(&pair, &started.file_id);
        assert!(pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_sender_that_cannot_resume_tells_the_receiver_to_stop() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);
        pair.core_a.lock().unwrap();
        std::fs::remove_file(staging::staging_path(
            &pair.core_a.outgoing_dir,
            &fid(&started.file_id),
        ))
        .unwrap();
        pair.core_a.unlock().unwrap();
        reconnect(&pair, true);

        let resumed = pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].direction, ResumedDirectionDto::Abandoned);
        assert_eq!(
            state_of(&pair, started.message_id),
            DeliveryStateDto::Failed
        );
        let notice = resumed[0].sealed_notice.clone().unwrap();
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), notice)
            .unwrap();

        assert_receiver_clean(&pair, &started.file_id);
    }

    #[test]
    fn a_lost_file_cancel_is_repeated_on_the_receivers_next_feedback() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);
        pair.core_a.lock().unwrap();
        std::fs::remove_file(staging::staging_path(
            &pair.core_a.outgoing_dir,
            &fid(&started.file_id),
        ))
        .unwrap();
        pair.core_a.unlock().unwrap();
        reconnect(&pair, true);
        let lost = pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap();
        assert_eq!(lost[0].direction, ResumedDirectionDto::Abandoned);
        let seen = watch_events(&pair.core_a);

        assert_eq!(
            pair.core_b
                .resume_transfers(pair.device_id_a.clone())
                .unwrap()
                .len(),
            1
        );
        let feedback = pair
            .core_b
            .file_feedback(pair.device_id_a.clone(), started.file_id.clone())
            .unwrap();
        pair.core_a
            .decrypt_incoming(pair.device_id_b.clone(), feedback)
            .unwrap();
        let requests = take_notice_requests(&seen);
        assert_eq!(requests.len(), 1);
        deliver_notice(
            &pair.core_a,
            &pair.core_b,
            pair.device_id_a.clone(),
            &requests[0],
        );

        assert_receiver_clean(&pair, &started.file_id);
    }

    #[test]
    fn a_sender_cancel_tells_the_receiver_to_stop() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);
        let seen = watch_events(&pair.core_a);

        pair.core_a
            .cancel_transfer(started.file_id.clone())
            .unwrap();
        let requests = take_notice_requests(&seen);
        assert_eq!(requests.len(), 1, "cancelar já pede o aviso");
        deliver_notice(
            &pair.core_a,
            &pair.core_b,
            pair.device_id_a.clone(),
            &requests[0],
        );

        assert_sender_clean(&pair, &started.file_id);
        assert_receiver_clean(&pair, &started.file_id);
    }

    /// A única mensagem de arquivo que B tem de A: a do recebimento.
    fn received_message(pair: &EstablishedPair) -> crate::ffi::types::MessageDto {
        let files: Vec<_> = pair
            .core_b
            .list_messages(pair.device_id_a.clone())
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == crate::ffi::types::MessageKindDto::File)
            .collect();
        assert_eq!(files.len(), 1);
        files.into_iter().next().unwrap()
    }

    #[test]
    fn a_file_being_received_shows_in_the_conversation_and_can_be_cancelled() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);
        let receiving = received_message(&pair);
        assert_eq!(receiving.kind, crate::ffi::types::MessageKindDto::File);
        assert_eq!(receiving.body, "grande.bin");
        assert_eq!(receiving.cancellable_file_id, Some(started.file_id.clone()));
        let seen = watch_events(&pair.core_b);

        pair.core_b
            .cancel_transfer(started.file_id.clone())
            .unwrap();
        let requests = take_notice_requests(&seen);
        deliver_notice(
            &pair.core_b,
            &pair.core_a,
            pair.device_id_b.clone(),
            &requests[0],
        );

        let after = received_message(&pair);
        assert_eq!(after.delivery_state, DeliveryStateDto::Failed);
        assert_eq!(after.cancellable_file_id, None);
        assert_receiver_clean(&pair, &started.file_id);
        assert_eq!(
            state_of(&pair, started.message_id),
            DeliveryStateDto::Rejected
        );
    }

    #[test]
    fn a_sender_cancel_marks_the_received_message_failed() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);
        let seen = watch_events(&pair.core_a);

        pair.core_a
            .cancel_transfer(started.file_id.clone())
            .unwrap();
        deliver_notice(
            &pair.core_a,
            &pair.core_b,
            pair.device_id_a.clone(),
            &take_notice_requests(&seen)[0],
        );

        let received = received_message(&pair);
        assert_eq!(received.delivery_state, DeliveryStateDto::Failed);
        assert_eq!(received.cancellable_file_id, None);
    }

    fn outgoing_message(pair: &EstablishedPair, message_id: i64) -> crate::ffi::types::MessageDto {
        pair.core_a.get_message(message_id).unwrap().unwrap()
    }

    #[test]
    fn cancelling_a_send_in_progress_marks_it_failed_and_neither_side_resumes() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);
        let before = outgoing_message(&pair, started.message_id);
        assert!(!before.can_cancel_queued);
        assert_eq!(before.cancellable_file_id, Some(started.file_id.clone()));
        let seen = watch_events(&pair.core_a);

        pair.core_a
            .cancel_transfer(started.file_id.clone())
            .unwrap();
        let requests = take_notice_requests(&seen);
        assert_eq!(requests.len(), 1);
        deliver_notice(
            &pair.core_a,
            &pair.core_b,
            pair.device_id_a.clone(),
            &requests[0],
        );

        let after = outgoing_message(&pair, started.message_id);
        assert_eq!(
            after.delivery_state,
            DeliveryStateDto::Failed,
            "a mensagem fica, como falha"
        );
        assert_eq!(after.cancellable_file_id, None);
        assert_sender_clean(&pair, &started.file_id);
        assert!(pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap()
            .is_empty());
        assert_receiver_clean(&pair, &started.file_id);
        assert_eq!(
            state_of(&pair, started.message_id),
            DeliveryStateDto::Failed,
            "retomar não reabre"
        );
    }

    #[test]
    fn a_finished_send_is_no_longer_cancellable() {
        let pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let path = write_temp_file(&dir_src, "a.bin", &[5u8; 20_000]);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), started.sealed_metadata.clone())
            .unwrap();
        drive(&pair, &started.file_id, 1);
        let dst = dir_dst.path().join("a.bin");
        let complete = pair
            .core_b
            .finish_receive_file(
                pair.device_id_a.clone(),
                started.file_id.clone(),
                dst.to_str().unwrap().to_owned(),
            )
            .unwrap()
            .expect("com sessão, o FILE_COMPLETE sai selado");
        pair.core_a
            .decrypt_incoming(pair.device_id_b.clone(), complete)
            .unwrap();

        assert_eq!(
            outgoing_message(&pair, started.message_id).cancellable_file_id,
            None
        );
        let received = received_message(&pair);
        assert_eq!(received.body, "a.bin");
        assert_eq!(received.delivery_state, DeliveryStateDto::Delivered);
        assert_eq!(received.cancellable_file_id, None);
    }

    #[test]
    fn cancelling_a_voice_note_being_received_marks_it_failed_and_stops_the_sender() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let path = write_temp_file(&dir_src, "voz.viska-audio", &[9u8; 4_096]);
        let started = pair
            .core_a
            .start_send_audio(pair.device_id_b.clone(), path, false)
            .unwrap();
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), started.sealed_metadata.clone())
            .unwrap();
        let received = pair.core_b.list_messages(pair.device_id_a.clone()).unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(
            received[0].cancellable_file_id,
            Some(started.file_id.clone())
        );
        let seen = watch_events(&pair.core_b);

        pair.core_b
            .cancel_transfer(started.file_id.clone())
            .unwrap();
        let requests = take_notice_requests(&seen);
        assert_eq!(requests.len(), 1);
        deliver_notice(
            &pair.core_b,
            &pair.core_a,
            pair.device_id_b.clone(),
            &requests[0],
        );

        let after = pair.core_b.get_message(received[0].id).unwrap().unwrap();
        assert_eq!(after.delivery_state, DeliveryStateDto::Failed);
        assert_eq!(after.cancellable_file_id, None);
        assert_receiver_clean(&pair, &started.file_id);
        assert_sender_clean(&pair, &started.file_id);
        assert_eq!(
            state_of(&pair, started.message_id),
            DeliveryStateDto::Rejected
        );
        assert!(pair
            .core_a
            .resume_transfers(pair.device_id_b.clone())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_receiver_cancel_whose_notice_was_lost_is_repeated_on_the_next_symbol() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        drive(&pair, &started.file_id, 1);
        let seen = watch_events(&pair.core_b);

        pair.core_b
            .cancel_transfer(started.file_id.clone())
            .unwrap();
        assert_eq!(
            take_notice_requests(&seen).len(),
            1,
            "o primeiro aviso se perde"
        );
        forget_notice_requests(&pair.core_b);
        let chunk = pair
            .core_a
            .next_outgoing_wire_chunk(started.file_id.clone())
            .unwrap()
            .unwrap();
        pair.core_b.ingest_incoming_wire_bytes(chunk).unwrap();
        let requests = take_notice_requests(&seen);
        assert_eq!(requests.len(), 1);
        deliver_notice(
            &pair.core_b,
            &pair.core_a,
            pair.device_id_b.clone(),
            &requests[0],
        );

        assert_sender_clean(&pair, &started.file_id);
        assert_eq!(
            state_of(&pair, started.message_id),
            DeliveryStateDto::Rejected
        );
    }

    /// Troca o recebimento de B por um cuja raiz Merkle não é a do conteúdo que A
    /// manda. Adulterar o `.staging` não serviria: a raiz é calculada sobre o
    /// que foi decodificado em memória, e uma página adulterada falha no AEAD.
    fn expect_another_root(pair: &EstablishedPair, file_id: &[u8]) {
        let stored = pair
            .core_b
            .store
            .find_file_transfer(&fid(file_id))
            .unwrap()
            .unwrap();
        let mut manifest = Manifest::decode(&stored.manifest_cbor).unwrap();
        manifest.merkle_root[0] ^= 1;
        pair.core_b.lock_transfers().unwrap().remove(&fid(file_id));
        std::fs::remove_file(staging::staging_path(
            &pair.core_b.staging_dir,
            &fid(file_id),
        ))
        .unwrap();
        let receive = ReceiveTransfer::start(
            manifest,
            stored.kind,
            &stored.transfer_secret,
            &pair.core_b.staging_dir,
        )
        .unwrap();
        pair.core_b
            .lock_transfers()
            .unwrap()
            .insert(fid(file_id), TransferHandle::Receive(receive));
    }

    #[test]
    fn a_receive_whose_root_does_not_match_tells_the_sender_to_stop() {
        let pair = established_pair();
        let (dir_src, dir_dst) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let path = write_temp_file(&dir_src, "a.bin", &[5u8; 20_000]);
        let started = pair
            .core_a
            .start_send_file(pair.device_id_b.clone(), path, false)
            .unwrap();
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), started.sealed_metadata.clone())
            .unwrap();
        expect_another_root(&pair, &started.file_id);
        drive(&pair, &started.file_id, 1);
        let dst = dir_dst.path().join("a.bin");
        let seen = watch_events(&pair.core_b);

        let finished = pair.core_b.finish_receive_file(
            pair.device_id_a.clone(),
            started.file_id.clone(),
            dst.to_str().unwrap().to_owned(),
        );
        assert!(matches!(finished, Err(FfiError::FileCorrupted)));
        assert_eq!(
            std::fs::metadata(&dst).unwrap().len(),
            0,
            "nada decifrado vai ao destino"
        );
        assert_receiver_clean(&pair, &started.file_id);
        assert_eq!(
            received_message(&pair).delivery_state,
            DeliveryStateDto::Failed
        );
        assert_eq!(
            take_notice_requests(&seen).len(),
            1,
            "o primeiro aviso se perde"
        );
        forget_notice_requests(&pair.core_b);

        pair.core_a.lock().unwrap();
        pair.core_a.unlock().unwrap();
        reconnect(&pair, true);
        assert_eq!(
            pair.core_a
                .resume_transfers(pair.device_id_b.clone())
                .unwrap()
                .len(),
            1
        );
        let chunk = pair
            .core_a
            .next_outgoing_wire_chunk(started.file_id.clone())
            .unwrap()
            .unwrap();
        pair.core_b.ingest_incoming_wire_bytes(chunk).unwrap();
        let requests = take_notice_requests(&seen);
        assert_eq!(
            requests.len(),
            1,
            "o símbolo do envio retomado pede o aviso"
        );
        deliver_notice(
            &pair.core_b,
            &pair.core_a,
            pair.device_id_b.clone(),
            &requests[0],
        );

        assert_sender_clean(&pair, &started.file_id);
        assert_eq!(
            state_of(&pair, started.message_id),
            DeliveryStateDto::Rejected
        );
    }

    #[test]
    fn a_resent_offer_of_a_cancelled_receive_is_answered_not_offered_again() {
        let dir_src = tempfile::tempdir().unwrap();
        let (pair, started) = pair_with_pending_offer(&dir_src);
        pair.core_b
            .accept_file_offer(started.file_id.clone())
            .unwrap();
        pair.core_b
            .cancel_transfer(started.file_id.clone())
            .unwrap();
        forget_notice_requests(&pair.core_b);
        let seen = watch_events(&pair.core_b);
        seen.lock().unwrap().clear();

        let offer = pair
            .core_a
            .seal_resumed_offer(pair.device_id_b.clone(), started.file_id.clone())
            .unwrap()
            .expect("a oferta ainda não teve resposta");
        pair.core_b
            .decrypt_incoming(pair.device_id_a.clone(), offer)
            .unwrap();

        assert!(pair
            .core_b
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_none());
        assert!(pair
            .core_b
            .unconfirmed_file_offers(pair.device_id_a.clone())
            .unwrap()
            .is_empty());
        let events = seen.lock().unwrap().clone();
        assert_eq!(
            events.len(),
            1,
            "nada de oferta nova, só o pedido de aviso: {events:?}"
        );
        deliver_notice(
            &pair.core_b,
            &pair.core_a,
            pair.device_id_b.clone(),
            &events[0],
        );
        assert_sender_clean(&pair, &started.file_id);
    }

    #[test]
    fn a_file_cancel_only_ends_a_receive_of_the_contact_that_sent_it() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        let device_a: [u8; DEVICE_ID_LEN] = pair.device_id_a.clone().try_into().unwrap();
        let other: [u8; DEVICE_ID_LEN] = [0xEE; DEVICE_ID_LEN];

        // O receptor mandando FILE_CANCEL ao emissor não encerra o envio.
        let mut sessions = pair.core_b.lock_sessions().unwrap();
        let from_b = seal_notice(
            sessions.get_mut(&device_a).unwrap(),
            &fid(&started.file_id),
            EndNotice::Cancel,
        )
        .unwrap();
        drop(sessions);
        pair.core_a
            .decrypt_incoming(pair.device_id_b.clone(), from_b)
            .unwrap();
        assert!(pair
            .core_a
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_some());

        // Outro contato não encerra o recebimento.
        pair.core_b
            .handle_incoming_file_cancel(other, &started.file_id)
            .unwrap();
        assert!(pair
            .core_b
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_some());

        // Corpo que não é exatamente um `file_id` é lixo.
        let mut long = started.file_id.clone();
        long.push(0);
        assert!(pair
            .core_b
            .handle_incoming_file_cancel(device_a, &long)
            .is_err());
        assert!(pair
            .core_b
            .store
            .find_file_transfer(&fid(&started.file_id))
            .unwrap()
            .is_some());
    }

    #[test]
    fn a_tombstone_answers_only_its_contact_and_until_the_retention_ceiling() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        let created = created_at(&pair.core_b, &started.file_id);
        pair.core_b
            .cancel_transfer(started.file_id.clone())
            .unwrap();
        forget_notice_requests(&pair.core_b);
        let file_id = fid(&started.file_id);

        assert!(pair
            .core_b
            .seal_end_notice(vec![0xEE; DEVICE_ID_LEN], started.file_id.clone())
            .unwrap()
            .is_none());
        assert!(!pair
            .core_b
            .notice_peer_activity(&file_id, Some([0xEE; DEVICE_ID_LEN])));
        assert!(pair.core_b.notice_peer_activity(&file_id, None));

        pair.core_b
            .enforce_transfer_deadlines_at(created + TRANSFER_RETENTION_SECS)
            .unwrap();
        assert!(pair
            .core_b
            .store
            .find_transfer_tombstone(&file_id, created)
            .unwrap()
            .is_none());
        assert!(!pair.core_b.notice_peer_activity(&file_id, None));
    }

    #[test]
    fn transfers_dropped_at_the_retention_ceiling_leave_no_tombstone() {
        let pair = established_pair();
        let dir_src = tempfile::tempdir().unwrap();
        let (started, _) = start_two_block_send(&pair, &dir_src);
        let created = created_at(&pair.core_a, &started.file_id);

        for core in [&pair.core_a, &pair.core_b] {
            core.enforce_transfer_deadlines_at(created + TRANSFER_RETENTION_SECS)
                .unwrap();
            assert!(core
                .store
                .find_transfer_tombstone(&fid(&started.file_id), created)
                .unwrap()
                .is_none());
        }
    }
}
