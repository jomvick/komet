# Subagents dans Overview et arbre sidebar — design

## Intention

Rendre les subagents repérables sans ouvrir le transcript manuellement :
- le menu **Overview** (barre de titre) liste les subagents du chat sélectionné avec leur statut live ;
- un clic sur un subagent ouvre son transcript dans le panneau droit et met en évidence sa ligne dans la sidebar ;
- la sidebar affiche les subagents sous le chat parent avec des lignes de branche (`├─` / `└─` dessinées), pour que la relation parent → subagent se voie d'un coup d'œil.

## Approche retenue

**UI ciblée, lignes virtuelles.** Les subagents restent des flux `WatchSubagent`/`WatchActivity` : aucun nouveau document `Chat`, aucun changement moteur/protocole. Le menu Overview et la sidebar lisent `Transcript::subagent_rows` du chat sélectionné (même source que la popup composer et les chips de spawn), donc le comportement est générique pour tous les harnesses qui normalisent leurs outils de spawn en `ToolCall::is_subagent_spawn`.

- **Overview** : section « Subagents » dans le menu de la barre de titre, visible quand un chat est sélectionné ; une ligne par subagent (pastille de statut, titre, `agent running/done/failed · outil · durée`). Clic → ferme le menu, ouvre/active l'onglet `RightSurface::Subagent` via `open_subagent_tab`.
- **Sidebar** : sous la ligne du chat sélectionné, lignes virtuelles compactes des subagents, avec trait vertical + coude horizontal dessinés dans une gouttière. Clic → même `open_subagent_tab`. La ligne active est celle dont l'onglet `Subagent` est la surface droite active (`resolved_right_active`), sans nouvel état de sélection.
- **Portée** : seuls les subagents du chat sélectionné (flux déjà chargé) sont listés ; pas de registre global tous chats ni d'arbre imbriqué multi-niveaux dans cette passe.

## Limites connues

- Une ville globale des agents en cours (tous les chats, niveaux imbriqués) demanderait un registre d'activité global et un travail moteur/protocole ultérieur.
- Les lignes subagents n'apparaissent que sous le chat sélectionné, puisque le transcript n'est chargé que pour celui-ci.

## Tests

- Helper pur de construction des lignes de branche (gating sur le chat sélectionné, dernier enfant marqué `is_last`) testé dans `sidebar.rs`.
- Les helpers existants `subagent_row_data`/`subagent_status_label` couvrent déjà le tri, le cap et les libellés live.
