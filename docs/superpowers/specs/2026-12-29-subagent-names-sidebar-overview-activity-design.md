# Noms de tâche, sidebar nettoyée, Overview repliable et vue d’activité — design

## Intention

Rendre la délégation de sous-agents lisible et discrète quand il n’y a plus rien à suivre :

- les sous-agents portent le nom de leur tâche au lieu du littéral `Tool` ;
- la sidebar n’encombre plus une session terminée : les lignes sous-agent disparaissent quand la session n’a plus de travail actif ;
- le menu **Overview** permet de replier la section Subagents ;
- la vue d’un sous-agent (panneau droit) devient une vraie vue d’activité : en-tête structuré et timeline des étapes du run, au lieu du transcript brut avec un seul chip d’outil.

## Ce qui existe déjà

- Les harness décodent un spawn en `ToolCall::Unknown { name: "Agent: <description>" }` (ou `Mcp` équivalent) ; `ToolCall::is_subagent_spawn()` est la porte unique. Le nom de tâche est donc déjà présent, mais `komet_proto::view::tool_chip_content` le réduit à `("Tool", "Agent: <description>")` et les surfaces sous-agent utilisent `chip_label`, d’où `Tool` partout.
- `SubagentRowData` porte `spawn.title`, `status`, `duration_ms`, `tool_count`, `model` et `live` (`WatchActivity`). Overview et les trois listes sidebar consomment déjà `Transcript::subagent_rows_all`.
- `SubagentPanel` reçoit le flux `WatchSubagent` (prompt, texte, appels/retours d’outils) et les compteurs `WatchActivity` ; il rend aujourd’hui les lignes avec le même rendu brut que le transcript principal.

## Approche retenue

**UI ciblée, sans changement moteur/protocole.** On garde les flux existants et les lignes virtuelles. On ajoute uniquement des helpers purs testables et du rendu.

### 1. Nom de tâche

- Ajouter `ToolCall::subagent_title(&self) -> Option<&str>` dans `crates/proto/src/agent.rs`, à côté de `is_subagent_spawn`/`subagent_model` : pour un spawn `Agent: <description>` (ou `Mcp` équivalent), retourne `<description>` trimée si non vide ; `None` sinon. Ne s’applique qu’aux spawns.
- `komet_proto::view::tool_chip_content` : pour un spawn avec titre, retourner le libellé `"Agent"` et le détail = titre de tâche (au lieu de `"Tool"` / `"Agent: …"`). Sans titre, garder le comportement actuel (`"Tool"`, nom brut).
- Partout où un `SubagentSpawn` est construit (`transcript.rs` pour la popup/les lignes/le transcript, `subagent.rs` pour un spawn imbriqué), titrer avec le helper, fallback `"Subagent"`.
- Conséquence : sidebar, Overview, popup composer, badge de chip et onglet affichent le nom de tâche ; aucune migration de doc.

### 2. Sidebar : masquer les sous-agents quand c’est terminé

- Helper pur dans `crates/ui/src/shell/sidebar.rs` :
  `sidebar_subagents_visible(status: ChatIndicator, rows: &[SubagentRowData]) -> bool`.
- Visible si le chat est `Working` ou `AwaitingInput`, ou si au moins une ligne sous-agent est encore `Running` (statut doc ou live). Caché sinon (`Completed`, `Idle`, `Errored` sans sous-agent actif).
- Appliquer dans les trois chemins sidebar (Threads, sessions actives, projets groupés y compris projet replié), en ne rendant aucune ligne sous-agent quand le helper dit faux. Les chips de spawn dans le transcript et la popup composer restent l’accès aux transcripts terminés.
- Overview n’est pas masqué par ce filtre : il garde la liste complète, repliable.

### 3. Overview : section Subagents repliable

- Ajouter `subagents_collapsed: bool` dans `GitHubHeader` (défaut `false`, donc ouvert comme aujourd’hui).
- L’en-tête `SUBAGENTS · N` devient une ligne cliquable avec chevron et `aria_expanded` ; le clic replie/déplie sans fermer le menu (`stop_propagation`).
- Replié : seul l’en-tête (compteur + chevron) reste visible. Déplié : lignes actuelles, avec le titre de tâche et le statut live.

### 4. Vue d’activité d’un sous-agent (`SubagentPanel`)

Garder `WatchSubagent`/`WatchActivity` et la dérivation `feed_entries`/`rows_for_entry`. Refondre le rendu :

- **En-tête structuré** : titre de tâche, pastille de statut (`Running` / `Done` / `Failed` avec point coloré), modèle si présent, ligne de métriques (durée écoulée ou terminale, nombre d’outils, outil courant quand ça tourne), et mention discrète de provenance (« Read-only · run journal »).
  - **Fraîcheur des métriques** (appel du builder) : un onglet ouvert pendant que l’enfant tournait garde un snapshot `spawn` potentiellement périmé (le doc n’est pas poussé dans `SubagentOpen`). Dans le panneau, le dernier frame `WatchActivity` vivant est donc prioritaire sur le snapshot pour le statut, le nombre d’outils et l’écoulé — y compris un frame terminal ou une reprise après steer — puis on retombe sur le snapshot `spawn` (doc) en l’absence de frame. Les autres surfaces (sidebar, Overview, popup, chips) gardent la précédence doc actuelle. Aucun câblage shell/right-pane/transcript supplémentaire.
- **Timeline d’activité** : padding confortable, rail/points d’étape discrets ou cartes empilées cohérentes :
  - messages utilisateur (prompt initial ou steer) en cartes neutres intitulées **Message** ; le journal ne distingue pas l’origine et le prompt du spawn n’est pas conservé dans `SubagentOpen`, donc on ne devine pas « Task » vs « Steer » (appel du builder) ;
  - texte de l’agent en Markdown lisible ;
  - chaque appel d’outil en carte compacte : icône, libellé (`Run`, `Read`, …), cible tronquée, état (`Running`/`Done`/`Failed`), chevron ; clic pour déplier Input / Output dans la carte. Plusieurs outils consécutifs restent des cartes d’étape séparées, pas un bloc brut.
  - une étape en cours a un accent visuel discret (bordure/teinte busy) ; les états permission/question/erreur/spawn imbriqué gardent leur comportement actuel, mis en forme dans la même colonne.
- **États** : attente de frame, flux vide réglé, flux fermé, host indisponible gardent des messages honnêtes (pas d’activité inventée, pas de zéro inventé).
- Pas de nouveau champ protocole, pas de contenu persisté, pas de fetch supplémentaire.

## Non-objectifs

- Pas de registre global inter-chats, pas d’arbre multi-niveaux dans la sidebar.
- Pas de changement au cap 5 / tri de la popup composer.
- Pas de refonte du transcript principal : seuls le libellé de chip spawn et le panneau sous-agent changent.

## Approches écartées

- Étendre `WatchActivity` pour pousser un historique d’activité riche : plus « temps réel » mais change protocole/moteur disproportionné.
- Polissage minimal (juste renommer/corriger l’en-tête) : ne règle pas le rendu brut et vide de la vue d’activité.

## Tests

- `komet-proto` : `subagent_title` (Agent: desc, Agent seul, non-spawn, espaces) et `tool_chip_content` des spawns.
- `komet-ui` : mise à jour des tests `subagent_row_data*` pour les titres de tâche ; test pur de visibilité sidebar (Working/AwaitingInput/Completed/Idle et sous-agent Running) ; test éventuel du helper d’état replié si extrait.
- Vérifications : `forge test -p komet-proto`, `forge test -p komet-ui`, `forge check -p komet-ui`, `forge fmt --all -- --check`.
- Limite connue : pas de test de rendu GPUI réel des cartes/timeline ; couverture par helpers purs + compilation + tests unitaires.
