// SPDX-License-Identifier: MIT OR Apache-2.0

use std::convert::Infallible;
use std::sync::Mutex;

use rand::rand_core::UnwrapErr;
use rand::rngs::{ChaCha20Rng, SysRng};
use rand::{CryptoRng, Rng as RngTrait, SeedableRng, TryCryptoRng, TryRng};

/// Cryptographically-secure random number generator using the ChaCha stream cipher.
///
/// ## Panics
///
/// Failures are critical and lead to a panic for the following reasons:
///
/// * Insufficient entropy from operation system
/// * Poisoned mutex
#[derive(Debug)]
pub struct Rng {
    rng: Mutex<ChaCha20Rng>,
}

impl Default for Rng {
    fn default() -> Self {
        let mut csprng = UnwrapErr(SysRng);
        Self::from_rng(&mut csprng)
    }
}

impl Clone for Rng {
    /// Derives new `Rng` seeded from current instance - instead of cloning the internal state.
    fn clone(&self) -> Self {
        Self::from_seed(self.random_array())
    }
}

impl Rng {
    /// Creates new `Rng` seeded from another cryptographically-secure random number generator.
    pub fn from_rng<R: CryptoRng + ?Sized>(csprng: &mut R) -> Self {
        let mut seed = [0; 32];
        csprng.fill_bytes(&mut seed);
        Self::from_seed(seed)
    }

    /// Returns array filled with random bytes.
    pub fn random_array<const N: usize>(&self) -> [u8; N] {
        let mut csprng = self.rng.lock().expect("poisoned csprng lock");
        let mut out = [0u8; N];
        csprng.fill_bytes(&mut out);
        out
    }

    /// Returns vector of given length filled with random bytes.
    pub fn random_vec(&self, len: usize) -> Vec<u8> {
        let mut csprng = self.rng.lock().expect("poisoned csprng lock");
        let mut out = vec![0u8; len];
        csprng.fill_bytes(&mut out);
        out
    }

    /// Creates new `Rng` from a fixed seed, for deterministic randomness in tests.
    #[cfg(any(test, feature = "test_utils"))]
    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            rng: Mutex::new(ChaCha20Rng::from_seed(seed)),
        }
    }

    #[cfg(not(any(test, feature = "test_utils")))]
    fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            rng: Mutex::new(ChaCha20Rng::from_seed(seed)),
        }
    }

    fn inner_mut(&mut self) -> &mut ChaCha20Rng {
        self.rng.get_mut().expect("poisoned csprng lock")
    }
}

impl TryCryptoRng for Rng {}

impl TryRng for Rng {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        self.inner_mut().try_next_u32()
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        self.inner_mut().try_next_u64()
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
        self.inner_mut().try_fill_bytes(dst)
    }
}

#[cfg(test)]
mod tests {
    use rand::CryptoRng;

    use super::Rng;

    #[test]
    fn rand_traits() {
        fn test<R: CryptoRng>(csprng: &mut R) -> [u8; 32] {
            let mut out = [0u8; 32];
            csprng.fill_bytes(&mut out);
            out
        }

        let mut rng = Rng::default();

        // Trait bounds are fulfilled.
        let _result = test(&mut rng);
    }

    #[test]
    fn derived_rngs() {
        let mut rng_1 = Rng::from_seed([1; 32]);
        let rng_2 = Rng::from_rng(&mut rng_1);
        let rng_3 = rng_1.clone(); // same as from_rng

        // Derived rngs have their own seed.
        assert_ne!(rng_1.random_array::<32>(), rng_2.random_array::<32>());
        assert_ne!(rng_1.random_array::<32>(), rng_3.random_array::<32>());
    }

    #[test]
    fn deterministic_randomness() {
        let sample_1 = {
            let rng = Rng::from_seed([1; 32]);
            rng.random_vec(128)
        };

        let sample_2 = {
            let rng = Rng::from_seed([1; 32]);
            rng.random_vec(128)
        };

        assert_eq!(sample_1, sample_2);
    }
}
