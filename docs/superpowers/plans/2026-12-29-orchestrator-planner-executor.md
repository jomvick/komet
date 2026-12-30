# Orchestrateur planner/executor — plan d’implémentation

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ajouter une orchestration séquentielle configurable dont la session parente planifie et synthétise, et dont chaque tâche est exécutée par une session enfant Komet normale.

**Architecture:** Le parent est la session orchestrateur ; la planification et les rapports restent dans son transcript. Les exécutions utilisent les sessions enfants/worktrees existants et gardent leurs propres transcripts. Les permissions effectives du parent plafonnent celles du planner, de la vérification et de chaque worker à chaque dispatch. L’UI persiste les préférences locales et les surcharges par conversation, et affiche les enfants dans la sidebar et Overview.

**Tech Stack:** Rust 2024, serde, komet-proto, komet-engine/RPC, GPUI, préférences locales existantes.
**Spec:** `docs/superpowers/specs/2026-12-29-orchestrator-planner-executor-design.md`

## Global Constraints

- L’orchestrateur est désactivé par défaut.
- Providers, modèles, efforts, comptes et capacités viennent des catalogues live Komet ; aucun modèle n’est codé en dur.
- Une tâche enfant est une session standard, une à la fois, dans son propre worktree ; aucune profondeur de worker supplémentaire.
- La permission active de la conversation est relue avant chaque dispatch et reste un plafond strict ; aucun changement de permission automatique.
- Le planner est sans écriture. Les permissions provider-specific non traduisibles sont refusées.
- L’état user-facing doit survivre à la fermeture de l’UI et être reconstituable depuis les conversations/enfants existants.
- Ne jamais lancer une commande arbitraire fournie par le planner ; les vérifications sont limitées aux commandes projet déterminées et exécutées selon la permission active.
- Aucun ajout de dépendance sans nécessité démontrée ; conserver les flux et conventions existants.

## Review Focus

- Le parent devient read-only pendant un run : aucun enfant en écriture ne part, même si le plan a été produit avant le changement de permission.
- Un modèle, compte ou provider désactivé entre la configuration et l’exécution bloque explicitement le dispatch ; aucun fallback silencieux.
- Un échec de création de worktree ou d’enfant laisse le parent et les tâches précédentes intacts.
- Une réponse de planner mal formée ou avec dépendance inconnue est rejetée sans exécuter de tâche.
- Un enfant est affiché sous son parent et s’ouvre en transcript normal, jamais dans le panneau de transcript spécial des subagents.
- Un arrêt/redémarrage ne doit ni perdre les enfants existants ni créer une seconde exécution pour une tâche déjà dispatchée.

---

### Task 1: Contrats d’orchestration et configuration de conversation

**Files:**
- Create: `crates/proto/src/orchestrator.rs`
- Modify: `crates/proto/src/lib.rs`
- Modify: `crates/proto/src/entities.rs`
- Modify: `crates/proto/src/agent.rs`
- Modify: `crates/rpc/src/lib.rs`

**Interfaces:**
- Produces: réglages globaux sérialisables, config de rôle provider/modèle/compte/effort, mode même/cross-provider, plan/tâches/dépendances/critères/permission demandée, statuts d’orchestration, résultats bornés et requêtes RPC typées.
- Consumes: `HarnessId`, `ReasoningLevel`, `SandboxLevel`, `ChatConfig`, `Model`, conventions serde camelCase existantes.

- [ ] **Step 1: Définir les types minimaux** avec valeurs optionnelles explicites pour les capacités non fournies par un provider.
- [ ] **Step 2: Ajouter les champs optionnels à `ChatConfig` et aux `RunRequest` nécessaires**, avec serde defaults afin que les anciennes sessions restent lisibles.
- [ ] **Step 3: Déclarer les RPC de démarrage, validation/rejet du plan, état de run et sélection d’un planner par conversation.**
- [ ] **Step 4: Vérifier le contrat par `forge check -p komet-proto -p komet-rpc`.**

### Task 2: Orchestration engine séquentielle

**Files:**
- Create: `crates/engine/src/orchestrator.rs`
- Modify: `crates/engine/src/lib.rs`
- Modify: `crates/engine/src/doc_host.rs`
- Modify: `crates/engine/src/sessions.rs`
- Modify: `crates/engine/src/rpc.rs`
- Modify: `crates/engine/tests/subagents.rs`

**Interfaces:**
- Produces: exécution start/approve/reject/watch, validation du plan JSON, dispatch séquentiel, vérification bornée, feedback, mémoire de résultats partagée limitée au run, reports au parent et synthèse ; chaque task id mappe à un chat enfant existant.
- Consumes: Task 1 contracts, `SessionsEngine::delegate_task`, `SessionsEngine::subscribe`, `HarnessRegistry::models`, workspace chat parentage, worktrees et statuts existants.

- [ ] **Step 1: Étendre le dispatch enfant** pour même provider et config explicite de rôle, tout en gardant worktree isolé, outils MCP désactivés et statut/transcript standards.
- [ ] **Step 2: Appliquer le plafond de permission** avant planner, vérification et chaque enfant ; si l’autorisation a baissé, bloquer/replanifier sans dispatch.
- [ ] **Step 3: Ajouter l’état d’orchestration local** et le reconstruire depuis les sessions enfant après redémarrage ; ne pas dupliquer un enfant déjà rattaché à la tâche.
- [ ] **Step 4: Orchestrer planner → validation optionnelle → un seul worker → vérifications disponibles → feedback borné → tâche suivante → synthèse.**
- [ ] **Step 5: Refuser JSON invalide, cycles/dépendances inconnues, dépassements token/durée/tentatives et choix provider/modèle/compte devenus indisponibles.**
- [ ] **Step 6: Ajouter les handlers RPC et relier les runs configurés au chemin d’exécution des commandes de chat.**
- [ ] **Step 7: Vérifier `forge check -p komet-engine -p komet-rpc`.**

### Task 3: Settings Orchestrator et surcharge par conversation

**Files:**
- Create: `crates/ui/src/settings/orchestrator.rs`
- Modify: `crates/ui/src/settings.rs`
- Modify: `crates/ui/src/shell/navigation.rs`
- Modify: `crates/ui/src/pickers.rs`
- Modify: `crates/ui/src/composer.rs`
- Modify: `crates/ui/src/state/reducers.rs`

**Interfaces:**
- Produces: section **Settings → Orchestrator**, off par défaut, contrôles de provider/modèle/compte/effort détectés, modes, fallback, retries, approbation et plafonds ; override planner persistant par conversation.
- Consumes: Task 1 config/contracts, `ListHarnesses`, `ListModels`, `ListAgentAccounts`, `UiSettings`, mutation `setChatConfig` et composants/popovers existants.

- [ ] **Step 1: Ajouter les préférences locales serde** sans migration destructive et avec orchestration off par défaut.
- [ ] **Step 2: Ajouter la section settings** à la navigation existante et afficher les catalogues live, chargements, erreurs et valeurs indisponibles.
- [ ] **Step 3: Ajouter l’override planner dans la conversation** en réutilisant la mutation de `ChatConfig` ; refuser un choix absent du catalogue courant.
- [ ] **Step 4: Vérifier `forge check -p komet-ui`.**

### Task 4: Sidebar, Overview et transcripts enfants

**Files:**
- Modify: `crates/ui/src/shell/sidebar.rs`
- Modify: `crates/ui/src/shell/spaces/rows.rs`
- Modify: `crates/ui/src/shell/overview.rs`
- Modify: `crates/ui/src/shell.rs`

**Interfaces:**
- Produces: session parent identifiée comme orchestrateur, enfants visibles dans les trois listes sidebar avec la présentation compacte de subagent ; Overview affiche le plan, les tâches, l’état, les contrôles d’approbation du plan et ouvre la session enfant par `open_chat`.
- Consumes: `Chat.parent_chat_id`, `ChatConfig`/orchestrator state de Task 1–2, `nest_session_rows`, sélection normale de chats et transcript standard existants.

- [ ] **Step 1: Dériver les titres et statuts des enfants** depuis les tâches et chats existants, sans ajouter un second arbre de sessions.
- [ ] **Step 2: Afficher les sessions exécuteur sous leur parent** dans Threads, espace et groupes projets ; conserver les interactions de ligne standard.
- [ ] **Step 3: Ajouter à Overview le plan, l’état, provider/modèle/compte, coût mesurable et boutons d’approbation/rejet lorsqu’attendus, avec clic ouvrant le transcript normal de l’enfant.**
- [ ] **Step 4: Garder prompt et réponses dans le transcript enfant uniquement** et rendre reports d’étape/synthèse dans le parent.
- [ ] **Step 5: Vérifier `forge check -p komet-ui`.**

### Task 5: Vérification finale et documentation

**Files:**
- Modify: `ARCHITECTURE.md`
- Modify: `docs/PARITY.md`
- Verify: workspace changes

- [ ] **Step 1: Documenter la frontière permission, le modèle de sessions parent/enfant et les limites de vérification disponibles.**
- [ ] **Step 2: Exécuter `forge fmt --all -- --check` et `git diff --check`.**
- [ ] **Step 3: Exécuter `forge check --workspace --all-targets`.**
- [ ] **Step 4: Relire les chemins d’erreur et l’absence d’élévation de permission ; noter les limites de validation par tests non exécutés.**

## Execution order

Task 1 précède Tasks 2–4. Task 2 et Task 3 peuvent avancer en parallèle après accord sur les contrats ; Task 4 attend les RPC/state de Task 2 et les données de session de Task 1. Task 5 ferme la branche après intégration.
