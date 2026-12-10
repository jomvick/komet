# Dictée vocale locale — design

## Intention

Permettre de dicter un brouillon dans le composer natif de Komet. Le micro capture localement ; une fois l’enregistrement arrêté, Parakeet transcrit hors ligne et ajoute le résultat au brouillon (sans remplacer son contenu). Cela vise les utilisateurs de Komet qui veulent saisir du texte parlé sans transmettre leur audio.

## Objectifs

- Bouton micro dans le composer : démarrer, arrêter puis transcrire.
- Capture micro dans le processus UI et inférence locale ; aucune donnée audio dans RPC, sync, fichiers persistants ou réseau.
- Installation explicite d’un modèle depuis Settings → Voice, téléchargement HTTPS vérifié par SHA-256 avant extraction ou usage.
- Profil par défaut int8 (~465 MB compressé), adapté à la machine cible i5-6200U/8 GB ; profil fp32 (~2,5 GB de poids) installable explicitement pour les machines plus puissantes. Les poids du modèle restent dans les données locales utilisateur et ne sont pas distribués avec Komet.
- Préférences locales sauvegardées dans `ui-settings.json`; le réglage sélectionne le profil de modèle utilisé si celui-ci est installé.
- Erreurs actionnables pour périphérique absent/inaccessible, format audio invalide, modèle absent/incomplet, téléchargement/empreinte/extraction invalides et transcription vide.
- Mentionner les licences et la provenance sans reprendre de code, d’assets ni de traductions OpenBot. Le code de Komet demeure sous MIT.

## Hors périmètre

- TTS, transcription streaming, envoi automatique du prompt, RPC, synchro audio, embarquement de poids dans les paquets, reconnaissance d’autres langues/moteaux, sélection de microphone et nettoyage audio avancé.
- Le profil fp32 n’est pas présenté comme « plus précis » : il s’agit de la référence non quantifiée, dont la sortie peut différer légèrement de l’int8.

## Approches

1. **CPAL + bindings Rust sherpa-onnx officiels, tout dans `komet-ui` (retenu).** Cela suit le parcours GPUI existant, n’ajoute aucun daemon ni surface réseau pour l’audio, et sherpa-onnx fournit le décodage offline transducer de Parakeet. Les coûts sont les bibliothèques système de capture (ALSA dev sur Linux), l’intégration native sherpa-onnx et l’attention au thread UI.
2. **Processus/CLI ASR externe.** Sépare l’UI du runtime natif mais ajoute une distribution du binaire, un protocole local, les mises à jour et davantage de surface d’échec ; non retenu pour un premier parcours.
3. **ASR distant.** Rejeté : viole la contrainte d’audio strictement local.

## Architecture et décisions

- Ajouter un module `crates/ui/src/voice.rs` responsable du catalogue épinglé, stockage local des modèles, téléchargement/validation/extraction sûrs, capture CPAL et inférence sherpa-onnx. Les opérations lourdes tournent hors du thread UI ; le callback CPAL ne fait qu’accumuler des échantillons bornés.
- Le runtime sherpa-onnx est utilisé via sa crate officielle Rust `sherpa-onnx` version 2.0.3 (Apache-2.0), et CPAL 0.15.3 (Apache-2.0). L’ASR requiert de l’audio mono 16 kHz ; convertir le signal de capture au format attendu hors du callback et traiter les formats/channels sans bloquer le rendu.
- Int8 : archive officielle sherpa-onnx, taille 487 211 443 octets et SHA-256 `1495e91b59d7fc53ddca91f3431758ec99f8fa253fdb0e1e851be0f72b14b0f9`, URL release `https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8.tar.bz2`. Extraction limitée aux fichiers attendus dans un dossier temporaire, validation puis renommage atomique.
- FP32 : fichiers sherpa-onnx du dépôt Hugging Face `csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3`, commit `5fcc0122fe87e8365e339e467af90c67b746218f`; télécharger uniquement les cinq fichiers runtime nécessaires (`encoder.onnx`, `encoder.weights`, `decoder.onnx`, `joiner.onnx`, `tokens.txt`) et vérifier leur SHA-256 épinglé avant activation. Taille des poids encoder : 2 435 420 160 octets. Pas d’archive tierce ni de lien flottant.
- Provenance des modèles : export sherpa-onnx des poids NVIDIA Parakeet TDT 0.6B v3. Les poids sont CC BY 4.0, attribution NVIDIA requise ; sherpa-onnx Apache-2.0. Conserver une notice lisible dans l’interface et une notice locale du modèle pour distinguer la licence du runtime/de l’application de celle des poids.
- Ajouter une section Voice aux réglages, stocker le profil sélectionné dans `UiSettings` avec `serde(default)` pour garder la compatibilité ascendante, et relayer les opérations d’installation au module voice.
- Le composer conserve le texte saisi avant dictée ; à l’arrêt, transcription ajoutée au brouillon avec un séparateur d’espace uniquement si nécessaire. Annulation/erreur ne perd pas le texte existant. Aucun texte n’est envoyé tant que l’utilisateur ne clique pas Send.
- Modèle par défaut sélectionné : int8. L’utilisateur peut choisir fp32 ; s’il n’est pas installé, le composer ne tente pas de le télécharger implicitement. « Télécharger/installer » reste une action explicite dans Voice.
- Les distributions Linux/macOS/Windows sont prises en compte ; mettre à jour le préflight Linux pour ALSA et la chaîne de liens/native runtime, puis vérifier le manifeste de confidentialité macOS si l’API d’entrée l’exige.

## Critères d’acceptation

1. Avec int8 installé et un micro accessible, démarrer puis arrêter produit du texte ajouté au brouillon et laisse l’utilisateur contrôler l’envoi.
2. Aucun audio ou signal du micro n’est transmis ou persisté ; les téléchargements de modèles sont initiés uniquement depuis Settings → Voice.
3. Une archive invalide, une somme incorrecte ou des chemins tar sortants ne remplacent pas un modèle installé.
4. Profil int8/fp32 sauvegardé/restauré ; les anciens fichiers de préférences chargent sans modification de valeur inattendue.
5. Modèle absent, micro indisponible, erreur callback et transcription vide sont signalés sans crash ni perte du draft.
6. Les tests UI/voice passent ; `cargo fmt --all`, `forge check --workspace --all-targets`, `forge clippy --workspace --all-targets -- -D warnings` et `forge test --workspace` sont exécutés et leurs limites/environnement rapportés.

## Détails laissés à l’implémentation

- Vérifier dans les API versionnées les chemins des bindings sherpa-onnx, l’intégration threading CPAL/GPUI et les métadonnées de permission requises à chaque OS.
- Épingler et tester les empreintes SHA-256 fp32 relevées pour ce commit HF ; toute différence en réponse HTTP échoue fermement.
- N’extraire qu’une liste fermée de fichiers ; aucune archive ou réponse réseau ne peut choisir un chemin d’écriture.
- Limiter la durée/mémoire d’un enregistrement et expliquer la limite dans l’UI.
