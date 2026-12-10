# Dictée vocale locale — plan d’implémentation

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ajouter une dictée locale au composer : capture micro puis transcription Parakeet hors ligne à l’arrêt, avec installation explicite des profils int8 ou fp32.

**Architecture:** `komet-ui::voice` contient catalogue modèle, installation vérifiée, capture CPAL, conversion et inférence sherpa-onnx ; les opérations lourdes sont exécutées hors du thread UI. Settings → Voice gère choix/installation ; le composer ne fait qu’enregistrer/arrêter et ajouter le texte au draft. Audio jamais transmis, persisté, ou inclus dans RPC/sync.

**Feature:** Voice est désactivée par défaut. Activer avec `cargo run --bin komet --features voice` ; tester le cœur avec `forge test --fast -p komet-ui --features voice voice::tests::`.

**Tech Stack:** Rust 2024, GPUI, CPAL 0.15.3, sherpa-onnx 2.0.3, reqwest/tokio déjà workspace, SHA-256. Modèle Parakeet TDT v3 25 langues, fp32/int8.

**Spec:** `docs/superpowers/specs/2026-12-09-local-voice-dictation-design.md`

## Global Constraints

- Tout l’audio est traité dans le processus UI local ; aucun audio ne passe par RPC, sync, fichiers persistants ou réseau.
- Aucun modèle n’est embarqué ; un utilisateur doit initier explicitement son téléchargement depuis Settings → Voice.
- Modèle int8 : URL `https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8.tar.bz2`, taille 487 211 443 octets, SHA-256 `1495e91b59d7fc53ddca91f3431758ec99f8fa253fdb0e1e851be0f72b14b0f9`.
- Modèle fp32 : source `csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3`, commit `5fcc0122fe87e8365e339e467af90c67b746218f`; ne télécharger que les cinq fichiers runtime listés dans le Task 1 et vérifier chaque SHA-256 fixé.
- Les poids NVIDIA Parakeet sont sous CC BY 4.0 et requièrent attribution ; sherpa-onnx et CPAL sont Apache-2.0 ; Komet reste sous MIT. Ne pas reprendre code, assets, ou traductions d’OpenBot.
- Profils prévus : int8 par défaut pour i5-6200U/8 Go (~465 MB compressé), fp32 facultatif (~2,55 GB de fichiers runtime), sans prétendre que fp32 est plus précis.
- Toute extraction d’archive utilise une liste fermée des fichiers permis et ne peut écrire hors d’un répertoire temporaire du modèle.
- Le draft existant survit à l’enregistrement, l’annulation et les erreurs ; le résultat non vide est ajouté sans envoyer le prompt.
- Une session audio est bornée à cinq minutes ; aucun buffer d’enregistrement ne dépasse cette limite.
- Les configurations `UiSettings` préexistantes sans les champs Voice restent valides et utilisent int8.

## Review Focus

- Somme/archive incorrecte ou téléchargement tronqué : rien n’est activé et l’ancien modèle reste utilisable — Task 1.
- Entrée tar avec chemin absolu, `..`, lien symbolique ou fichier inattendu : rejetée avant écriture hors destination — Task 1.
- Profil absent ou incomplet, chargement sherpa invalide : aucun enregistrement ne démarre et erreur actionnable — Task 2.
- Micro/format audio inaccessible, buffer trop long, callback en erreur : flux arrêté proprement, draft préservé — Task 2.
- Signal mono/stéréo et fréquences 16/44,1/48 kHz : conversion en mono 16 kHz déterministe sans crash ni dégradation de frontière — Task 2.

---

## Structure des fichiers

- `crates/ui/src/voice.rs` — catalogue de deux modèles, SHA, chemins, downloader/extracteur sûr, capture, conversion, reconnaissance, tests unitaires.
- `crates/ui/src/lib.rs` — expose `voice`.
- `crates/ui/src/settings.rs` — sélection persistée `VoiceModel` dans `UiSettings`.
- `crates/ui/src/settings/voice.rs` — page Voice, états et installation explicite, évènements.
- `crates/ui/src/shell/navigation.rs` — destination Settings → Voice.
- `crates/ui/src/shell.rs` — création page, gestion des évènements et persistance.
- `crates/ui/src/shell/sidebar.rs` — icône distincte et navigation.
- `crates/ui/src/shell/tests.rs` — contrat nombre/présence/label/icône destination.
- `crates/ui/src/composer.rs` — bouton micro, état capture/transcription, insertion dans le brouillon.
- `Cargo.toml`, `Cargo.lock`, `crates/ui/Cargo.toml` — dépendances workspace et UI.
- `.github/workflows/release.yml`, `dist/macos/Info.plist`, `dist/README.md` si nécessaire — paquets système/linkage et permission micro.

### Task 1: Catalogue épinglé et installation de modèles

**Files:**
- Modify: `Cargo.toml`, `crates/ui/Cargo.toml`
- Modify: `crates/ui/src/lib.rs`
- Create: `crates/ui/src/voice.rs`

**Interfaces:**
- Produces `VoiceModel::{ParakeetInt8, ParakeetFp32}`, `VoiceModel::label()`, `VoiceModel::model_dir(data_dir: &Path)`, `VoiceModel::is_installed(data_dir: &Path) -> bool`, `install_model(model: VoiceModel, data_dir: &Path, progress: impl Fn(u64, Option<u64>) + Send + 'static) -> Result<PathBuf, VoiceError>`.
- Téléchargement asynchrone côté caller ; contrôles fichier/extraction en worker, jamais dans callback réseau ou UI.
- `VoiceError` garde causes utiles, sans inclure secret ni audio.

- [ ] **Step 1: Écrire les tests rouges** pour les IDs/labels, absence par défaut, présence exigeant tous les fichiers nécessaires, chemins déterministes, validation des chemins d’archive (seuls fichiers permis ; rejeter `../`, absolu, lien et fichier inattendu), manifeste FP32 et vérification checksum d’un downloader/test helper.
- [ ] **Step 2: Exécuter les tests** : `forge test --fast -p komet-ui --features voice voice::tests::` ; constater échec lié aux APIs voice absentes, non à un build environnemental.
- [ ] **Step 3: Ajouter les dépendances** `cpal = "0.15.3"`, `sherpa-onnx = "=2.0.3"`, `bzip2 = "0.4"`, `tar = "0.4"` en workspace puis référencées depuis UI ; utiliser reqwest et sha2 existants.
- [ ] **Step 4: Implémenter** l’énumération et catalogue. Int8 : digest archive du header ; fichiers runtime `encoder.int8.onnx`, `decoder.int8.onnx`, `joiner.int8.onnx`, `tokens.txt`. FP32 : manifestes avec les SHA suivants : `encoder.onnx`=`36b758364dfddce472b9a9f75bf6049bbd35c886d7927e3eda80d4ceb3348512`, `encoder.weights`=`3af3f51af5f2d01dbbf5af47d42c7962a2c205f11004254bb4f2b979862f39a8`, `decoder.onnx`=`caed31af1bb08edcc09a01a1c3cbb4d4eb5bfdb9c4e5f307012f84bbf5dbfdbc`, `joiner.onnx`=`0f294e5ba9021a3d80e492de94abe4c116f0afce78452c7debb5dd07690d0340`, `tokens.txt`=`16df99e6bbb08403eeba37c0b997e3062f0b9c108207e4cfb8a5ef6b07744a38`.
- [ ] **Step 5: Implémenter téléchargement sûr** : écrire en temporaire, hash incrémental, échouer/effacer fichier si mismatch ; fp32 récupère les cinq fichiers depuis `/resolve/5fcc0122fe87e8365e339e467af90c67b746218f/{filename}`. Int8 vérifie le SHA avant BzDecoder, ne permet que les quatre fichiers runtime et répertoire `test_wavs` ignoré ou sauté ; rejeter les types tar non-fichiers. Construire dans `*.partial`, vérifier les fichiers attendus puis `rename` atomique vers le profil final ; ne jamais écraser une installation valide au début du téléchargement.
- [ ] **Step 6: Rejouer les tests ciblés**, ajouter tests hash mismatch/troncature et extraction malveillante via tar construit en mémoire/tempdir ; attendu : échec sans sortie conservée, modèles installés inchangés.

### Task 2: Capture locale et reconnaissance offline

**Files:**
- Modify: `crates/ui/src/voice.rs`
- Test: `crates/ui/src/voice.rs`

**Interfaces:**
- Produces `VoiceCapture::start() -> Result<VoiceCapture, VoiceError>`, `VoiceCapture::stop(self) -> Result<Vec<f32>, VoiceError>` et `transcribe(model: VoiceModel, data_dir: &Path, samples: &[f32]) -> Result<String, VoiceError>`.
- La capture stocke au plus cinq minutes de signal d’entrée, et arrête/rejette proprement un flux trop long ; callback CPAL ne fait qu’accumuler dans un buffer borné/thread-safe.
- Conversion pure `convert_to_16khz_mono(samples: &[f32], channels: u16, source_rate: u32) -> Result<Vec<f32>, VoiceError>` utilisée avant `OfflineRecognizer`; entrée 16k, 44.1k, 48k ; supporte les formats CPAL numériques communs et rejette tout format inconnu.

- [ ] **Step 1: Écrire tests rouges** sur conversion de sinus mono/stéréo, durée exacte attendue à 16kHz, entrée vide, canaux invalides et rejection format non supporté ; couverture explicite max-5-minutes.
- [ ] **Step 2: Vérifier l’échec** avec le test voice ciblé.
- [ ] **Step 3: Implémenter conversion/capture** avec CPAL, `default_input_device`, `default_input_config`, callback sans logs bloquants ; fermer stream au stop et remonter les erreurs callback. Convertir tout hors callback.
- [ ] **Step 4: Implémenter** `transcribe` avec `OfflineRecognizerConfig`, modèle transducer, `model_type="nemo_transducer"`, CPU, un thread (cible 2 cœurs), 16kHz ; valider modèle présent avant création recognizer ; nettoyer espaces et rejeter un résultat vide.
- [ ] **Step 5: Exécuter tests ciblés**, inclure test fake-device-free du contrat état/buffer et test de config/model path sans initialiser de modèle. Ne pas nécessiter téléchargement micro/modèle au test automatique.

### Task 3: Préférences persistées et réglages Voice

**Files:**
- Modify: `crates/ui/src/settings.rs`
- Create: `crates/ui/src/settings/voice.rs`
- Modify: `crates/ui/src/shell/navigation.rs`
- Modify: `crates/ui/src/shell/sidebar.rs`
- Modify: `crates/ui/src/shell.rs`
- Modify: `crates/ui/src/shell/tests.rs`

**Interfaces:**
- `UiSettings.voice_model: VoiceModel`, `#[serde(default)]`, par défaut `ParakeetInt8`.
- `VoiceSettingsEvent::ModelChanged(VoiceModel)` et `VoiceSettingsEvent::Install(VoiceModel)` ; la page affiche état installed/missing/downloading/error et une action explicite par profil.
- Shell conserve `Entity<VoiceSettingsPage>` et `Subscription`; `Install` démarre `install_model` en tâche asynchrone, notifie progression et persiste le modèle choisi uniquement sur `ModelChanged`.

- [ ] **Step 1: Test rouge** sur anciens JSON sans `voiceModel`, aller-retour valeur int8/fp32 et valeurs inconnues fallback au défaut ; tester SettingsSection::Voice navigation label + icône unique + groupe App.
- [ ] **Step 2: Exécuter le test et constater l’échec**.
- [ ] **Step 3: Implémenter** préférence et tests de compatibilité.
- [ ] **Step 4: Créer VoicePage** : int8 recommandé/configuré, fp32 facultatif avec taille approximative, consentement via bouton explicite, progression/erreur/retry ; expliquer que l’ASR est offline et que seul le download modèle accède au réseau, et afficher attribution NVIDIA CC BY 4.0 et sherpa-onnx Apache-2.0.
- [ ] **Step 5: Relier route/sidebar/shell**, téléchargement hors UI et rafraîchissement de la page à progression/fin/erreur ; empêcher plusieurs installations identiques simultanées.
- [ ] **Step 6: Vérifier tests Voice et tests route/settings**, sans déclencher de vrai download dans tests.

### Task 4: Dictée dans le composer

**Files:**
- Modify: `crates/ui/src/composer.rs`
- Modify: `crates/ui/src/voice.rs` seulement si une interface task-2 réellement insuffisante ; faire un test rouge avant tout changement.

**Interfaces:**
- `Composer` ajoute état `Idle | Recording | Transcribing`, enregistrements/résultats par draft, `VoiceCapture`, et une `Task<()>` d’inférence cancellable.
- Aucun texte de draft ne quitte le composer avant la commande Send explicite.

- [ ] **Step 1: Écrire tests rouges** d’un helper pur qui ajoute transcription au draft : texte vide ne change rien, draft vide devient transcription, draft non vide ajoute un espace si nécessaire, respecte espaces/newlines déjà présents.
- [ ] **Step 2: Vérifier échec attendu** avant implémentation.
- [ ] **Step 3: Implémenter helper** et tests verts.
- [ ] **Step 4: Ajouter bouton micro** distinct du bouton Send : idle démarre capture avec validation que modèle sélectionné est installé ; recording arrête le flux puis lance inférence hors-thread UI ; état transcribing interdit un deuxième départ ; annulation/error rend le contrôle idle et préserve draft ; succès non vide insère à la position de curseur selon API input actuelle sans effacer le reste.
- [ ] **Step 5: Ajouter libellés/états** visibles et accessibles (« Start dictation », « Stop & transcribe », « Transcribing… », message micro/modèle/décodage), tooltip avec durée max et traitement local. Le bouton Stop reste arrête l’enregistrement seulement, jamais le run agent.
- [ ] **Step 6: Vérifier tests helper** et inspection/compile UI en dernière phase globale.

### Task 5: Permissions, documentation de distribution et vérification finale

**Files:**
- Modify seulement si requis après preuve : `.github/workflows/release.yml`, `dist/macos/Info.plist`, `dist/README.md`.
- Modify: `docs/PARITY.md` si le registre des fonctionnalités l’exige.

- [ ] **Step 1: Confirmer par code et docs CPAL** les prérequis par OS ; documenter libasound2-dev dans Linux preflight, vérifier permission microphone macOS avant d’ajouter une clé Info.plist, noter runtime/linkage sherpa-onnx et dépendances Windows/macOS.
- [ ] **Step 2: `cargo fmt --all -- --check`**, corriger tout formatage puis `cargo fmt --all`.
- [ ] **Step 3: Exécuter vérification ciblée** `forge test --fast -p komet-ui --features voice` et `forge check -p komet-ui --features voice`; si l’API système du runner empêche CPAL/sherpa, rapporter précisément et faire ce qui reste possible.
- [ ] **Step 4: Exécuter à la toute fin** `forge check --workspace --all-targets`, `forge clippy --workspace --all-targets -- -D warnings`, `forge test --workspace`; relancer une vérification après correction de tout échec.
- [ ] **Step 5: Inspecter diff** `git status --short`, `git diff --check`, `git diff --stat`, vérifier que seul le worktree `komet-voice` est modifié, qu’aucun poids/modèle/temporaire n’est tracké et qu’aucune donnée audio/log audio n’existe dans code/persist/RPC. Ne pas commit ni push tant que l’utilisateur n’a pas demandé l’étape de livraison.

## Résultats de validation

- `forge fmt --all -- --check`, `git diff --check`, les tests ciblés de dictée et les 11 tests `voice::tests` passent.
- `forge check -p komet --features voice --bin komet` et `forge clippy -p komet-ui --features voice -- -D warnings` passent.
- `forge check --workspace --all-targets` passe.
- Clippy global est bloqué par `clippy::items_after_test_module` dans `crates/ui/src/settings/automations.rs`, hors périmètre voix.
- `forge test --workspace` échoue dans `crates/engine/tests/device_routing.rs` : trois tests expirent en attendant le relais (`device-b`). La suite UI complète a aussi un échec préexistant reproductible isolément dans `state::tests::bootstrap_reports_local_assembly_failure_before_returning_a_handle`; 651 autres tests UI passent.
- Aucun modèle n’a été téléchargé et aucun test avec un vrai microphone n’a été effectué. Aucun commit ni push.
