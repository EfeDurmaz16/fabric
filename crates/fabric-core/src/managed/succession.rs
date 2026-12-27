//! Which machine manages a set of jobs, and how that changes hands (ADR
//! 0037).
//!
//! Invariant: at any time the machines that know a lineage agree on its
//! manager once they have talked, whatever order they heard in. The
//! succession with the higher `standing` wins everywhere, and `standing` is
//! a total order over successions of one lineage. A step counts only with
//! the signature of the manager it takes the jobs from, and the lineage is
//! a digest of the first manager's key, so nobody but the chosen machine
//! can claim jobs, and nobody can claim a lineage they did not start.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::Term;
use crate::id::NodeId;

/// The most hand-overs one lineage may have. Each is a person's command;
/// the bound keeps what a peer can make a node hold and verify small.
pub const MAX_STEPS: usize = 256;

/// The name of one list of managed jobs, for its whole life, whichever
/// machine manages it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Lineage([u8; 32]);

impl fmt::Display for Lineage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for Lineage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Lineage({self})")
    }
}

/// An ed25519 signature.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Signature([u8; 64]);

impl Signature {
    /// Wraps the 64 raw bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 64]) -> Signature {
        Signature(bytes)
    }

    /// The 64 raw bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 64] {
        &self.0
    }
}

impl fmt::Debug for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Signature(..)")
    }
}

// serde has no impl for an array of 64; two halves have one.
impl Serialize for Signature {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (a, b) = self.0.split_at(32);
        (a, b).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Signature {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (a, b): (Vec<u8>, Vec<u8>) = Deserialize::deserialize(deserializer)?;
        let mut out = [0; 64];
        if a.len() != 32 || b.len() != 32 {
            return Err(serde::de::Error::custom("a signature is 64 bytes"));
        }
        out[..32].copy_from_slice(&a);
        out[32..].copy_from_slice(&b);
        Ok(Signature(out))
    }
}

/// One machine's signed word that another may manage its jobs under `term`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Appointment {
    /// The term the chosen machine would manage under.
    pub term: Term,
    /// The manager that chose it.
    pub from: NodeId,
    /// The machine it chose.
    pub to: NodeId,
    /// `from`'s signature over `message`.
    pub signature: Signature,
}

/// Why a succession is not to be believed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SuccessionError {
    /// More than `MAX_STEPS` steps.
    #[error("{count} hand-overs, above the {MAX_STEPS} bound")]
    TooLong {
        /// How many it has.
        count: usize,
    },
    /// A step does not take the jobs from the manager before it.
    #[error("hand-over {step} is not from the machine that managed the jobs then")]
    Broken {
        /// The step, from 1.
        step: usize,
    },
    /// A step's term is not above the one before it.
    #[error("hand-over {step} does not raise the term")]
    TermNotRaised {
        /// The step, from 1.
        step: usize,
    },
    /// A step's signature is not its manager's.
    #[error("hand-over {step} is not signed by the machine that managed the jobs then")]
    BadSignature {
        /// The step, from 1.
        step: usize,
    },
}

/// The managers of one lineage in order, from the machine that started it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Succession {
    /// The machine that made the list and managed it under the first term.
    founder: NodeId,
    /// Tells apart two lists the same machine made.
    nonce: [u8; 16],
    /// Every hand-over since.
    steps: Vec<Appointment>,
}

impl Succession {
    /// The succession of a list `founder` made and still manages.
    #[must_use]
    pub const fn founded(founder: NodeId, nonce: [u8; 16]) -> Succession {
        Succession {
            founder,
            nonce,
            steps: Vec::new(),
        }
    }

    /// The name of the list.
    #[must_use]
    pub fn lineage(&self) -> Lineage {
        let mut hash = blake3::Hasher::new_derive_key("fabric.managed.lineage.v1");
        hash.update(&self.founder.to_bytes());
        hash.update(&self.nonce);
        Lineage(*hash.finalize().as_bytes())
    }

    /// The machine that manages the jobs.
    #[must_use]
    pub fn manager(&self) -> NodeId {
        self.steps.last().map_or(self.founder, |step| step.to)
    }

    /// The machine that manages the jobs, or did, before the last step.
    /// `None` when there is no step.
    #[must_use]
    pub fn manager_before(&self) -> Option<NodeId> {
        self.steps.last().map(|step| step.from)
    }

    /// The term it manages them under.
    #[must_use]
    pub fn term(&self) -> Term {
        self.steps.last().map_or(Term::FIRST, |step| step.term)
    }

    /// Whether the jobs changed hands at least once.
    #[must_use]
    pub fn handed_over(&self) -> bool {
        !self.steps.is_empty()
    }

    /// What decides between two successions of one lineage. The term does;
    /// the machine's id breaks a tie, which two people make when each has a
    /// different backup take over at once.
    #[must_use]
    pub fn standing(&self) -> (Term, NodeId) {
        (self.term(), self.manager())
    }

    /// The bytes `from` signs to let `to` manage the jobs under `term`.
    #[must_use]
    pub fn message(lineage: Lineage, term: Term, from: NodeId, to: NodeId) -> Vec<u8> {
        let mut out = b"fabric.managed.appointment.v1\0".to_vec();
        out.extend_from_slice(&lineage.0);
        out.extend_from_slice(&term.get().to_be_bytes());
        out.extend_from_slice(&from.to_bytes());
        out.extend_from_slice(&to.to_bytes());
        out
    }

    /// This succession with `step` after it.
    #[must_use]
    pub fn then(&self, step: Appointment) -> Succession {
        let mut next = self.clone();
        next.steps.push(step);
        next
    }

    /// This succession with its manager going on under `step`, a later term
    /// it gives itself. What it signed for others before stands below that.
    /// A last step of this kind is replaced: only what the manager signed
    /// since rests on it.
    #[must_use]
    pub fn renewed(&self, step: Appointment) -> Succession {
        let mut steps = self.hand_overs().to_vec();
        steps.push(step);
        Succession { steps, ..*self }
    }

    /// The steps up to the one that made the manager what it is, without
    /// the later term it may have given itself since.
    fn hand_overs(&self) -> &[Appointment] {
        match self.steps.split_last() {
            Some((last, before)) if last.from == last.to => before,
            _ => &self.steps,
        }
    }

    /// Whether this is `earlier` with nothing but its manager going on
    /// under a later term.
    #[must_use]
    pub fn goes_on_from(&self, earlier: &Succession) -> bool {
        self.lineage() == earlier.lineage()
            && self.term() > earlier.term()
            && self.manager() == earlier.manager()
            && self.hand_overs() == earlier.hand_overs()
    }

    /// This succession as it was before its last step.
    #[must_use]
    pub fn before(&self) -> Succession {
        let mut before = self.clone();
        before.steps.pop();
        before
    }

    /// Checks every step; `signed` says whether a signature is a node's
    /// over a message. The founder needs no proof: the lineage is a digest
    /// of its key.
    pub fn check(
        &self,
        signed: impl Fn(NodeId, &[u8], &Signature) -> bool,
    ) -> Result<(), SuccessionError> {
        if self.steps.len() > MAX_STEPS {
            return Err(SuccessionError::TooLong {
                count: self.steps.len(),
            });
        }
        let lineage = self.lineage();
        let (mut manager, mut term) = (self.founder, Term::FIRST);
        for (at, step) in self.steps.iter().enumerate() {
            let number = at + 1;
            if step.from != manager {
                return Err(SuccessionError::Broken { step: number });
            }
            if step.term <= term {
                return Err(SuccessionError::TermNotRaised { step: number });
            }
            let message = Succession::message(lineage, step.term, step.from, step.to);
            if !signed(step.from, &message, &step.signature) {
                return Err(SuccessionError::BadSignature { step: number });
            }
            (manager, term) = (step.to, step.term);
        }
        Ok(())
    }

    /// The bytes a journal keeps.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).unwrap_or_default()
    }

    /// Reads what `encode` wrote; `None` for anything else.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Succession> {
        let (found, rest) = postcard::take_from_bytes(bytes).ok()?;
        rest.is_empty().then_some(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: NodeId = NodeId::from_bytes([1; 32]);
    const B: NodeId = NodeId::from_bytes([2; 32]);
    const C: NodeId = NodeId::from_bytes([3; 32]);

    fn term(n: u64) -> Term {
        Term::new(n).unwrap()
    }

    /// A stand-in for ed25519: the signer's id and the message's digest.
    fn sign(node: NodeId, message: &[u8]) -> Signature {
        let mut out = [0; 64];
        out[..32].copy_from_slice(&node.to_bytes());
        out[32..].copy_from_slice(blake3::hash(message).as_bytes());
        Signature(out)
    }

    fn signed(node: NodeId, message: &[u8], signature: &Signature) -> bool {
        sign(node, message) == *signature
    }

    fn step(list: &Succession, n: u64, from: NodeId, to: NodeId) -> Appointment {
        Appointment {
            term: term(n),
            from,
            to,
            signature: sign(
                from,
                &Succession::message(list.lineage(), term(n), from, to),
            ),
        }
    }

    #[test]
    fn a_new_list_is_its_founders_under_the_first_term() {
        let list = Succession::founded(A, [7; 16]);
        assert_eq!(list.standing(), (Term::FIRST, A));
        assert!(!list.handed_over());
        assert_eq!(list.check(|_, _, _| false), Ok(()));
        assert_ne!(
            list.lineage(),
            Succession::founded(A, [8; 16]).lineage(),
            "two lists of one machine have two names"
        );
    }

    #[test]
    fn only_the_manager_can_hand_the_jobs_on() {
        let list = Succession::founded(A, [7; 16]);
        let to_b = list.then(step(&list, 2, A, B));
        let to_c = to_b.then(step(&list, 3, B, C));
        assert_eq!(to_c.check(signed), Ok(()));
        assert_eq!(to_c.standing(), (term(3), C));
        assert_eq!(to_c.lineage(), list.lineage());

        // C signs for itself in A's name.
        let mut forged = step(&list, 2, A, C);
        forged.signature = sign(C, b"anything");
        assert_eq!(
            list.then(forged).check(signed),
            Err(SuccessionError::BadSignature { step: 1 })
        );
        // C was never the manager.
        assert_eq!(
            list.then(step(&list, 2, C, C)).check(signed),
            Err(SuccessionError::Broken { step: 1 })
        );
        // An appointment of A's from before B took over.
        assert_eq!(
            to_b.then(step(&list, 3, A, C)).check(signed),
            Err(SuccessionError::Broken { step: 2 })
        );
        assert_eq!(
            list.then(step(&list, 1, A, B)).check(signed),
            Err(SuccessionError::TermNotRaised { step: 1 })
        );
    }

    #[test]
    fn a_manager_that_goes_on_stands_above_what_it_signed_before() {
        let list = Succession::founded(A, [7; 16]);
        let to_b = list.then(step(&list, 2, A, B));
        let on = list.renewed(step(&list, 3, A, A));
        assert_eq!(on.check(signed), Ok(()));
        assert!(on.standing() > to_b.standing());
        let to_c = on.then(step(&list, 4, A, C));
        assert_eq!(to_c.check(signed), Ok(()));
        assert_eq!(to_c.before(), on);

        // It does so again and again, and the chain stays as long.
        let later = on.renewed(step(&list, 5, A, A));
        assert_eq!(later.check(signed), Ok(()));
        assert_eq!(later.steps.len(), on.steps.len());
        assert!(later.standing() > to_c.standing());

        assert!(on.goes_on_from(&list) && later.goes_on_from(&on));
        assert!(!on.goes_on_from(&later) && !to_c.goes_on_from(&on));
        // A came back through B, so what A had before is not the list now.
        let back = to_b.then(step(&list, 3, B, A));
        assert!(!back.goes_on_from(&list));
        assert!(back.renewed(step(&list, 4, A, A)).goes_on_from(&back));
    }

    #[test]
    fn an_appointment_is_for_one_list_only() {
        let (one, two) = (
            Succession::founded(A, [7; 16]),
            Succession::founded(A, [8; 16]),
        );
        assert_eq!(
            two.then(step(&one, 2, A, B)).check(signed),
            Err(SuccessionError::BadSignature { step: 1 })
        );
    }

    #[test]
    fn what_a_journal_keeps_reads_back_whole() {
        let list = Succession::founded(A, [7; 16]);
        let handed = list.then(step(&list, 2, A, B));
        let bytes = handed.encode();
        assert_eq!(Succession::decode(&bytes), Some(handed));
        assert_eq!(Succession::decode(&bytes[..bytes.len() - 1]), None);
        assert_eq!(Succession::decode(&[bytes.as_slice(), &[0]].concat()), None);
    }
}
