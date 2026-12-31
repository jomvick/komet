# Orchestrateur planner/executor — design

## Objectif

Ajouter une orchestration séquentielle de tâches de développement : planifier, faire valider si configuré, dispatcher un worker isolé, vérifier son résultat, puis synthétiser l’avancement et le résultat final.

## Architecture retenue

L’orchestrateur est une machine à états côté engine. Il utilise le catalogue de modèles réellement renvoyé par les harnesses, le registre de sessions existant et le service de worktrees. Un planner ne reçoit aucun outil d’écriture. Chaque tâche est exécutée par une session enfant existante dans son propre worktree ; les workers restent séquentiels et de profondeur un.

Les réglages sont persistés dans les préférences locales de Komet, désactivés par défaut. La conversation qui démarre l’orchestration est la session parente de l’orchestrateur. Chaque exécution est une vraie session enfant, rattachée à cette parente avec le mécanisme existant de sessions déléguées ; elle conserve son prompt, ses réponses et son transcript normaux. Une surcharge de planner est propre à la session parente.

## Parcours

1. À l’envoi d’une demande avec l’orchestrateur activé, le planner reçoit les permissions effectives de la conversation et produit un plan JSON validé : identifiant, objectif, dépendances, contexte/fichiers, permission nécessaire et critères d’acceptation testables pour chaque tâche.
2. Si la validation humaine est activée, l’UI affiche le plan et attend son acceptation ou son rejet. Sinon, le plan est dispatché immédiatement.
3. Avant chaque dispatch, l’engine relit la permission effective de la conversation. Il choisit l’executor configuré, crée une session enfant dans un worktree et ne lui transmet que le contexte de la tâche et les critères d’acceptation. La permission du worker est plafonnée par celle de la conversation.
4. Après la fin du worker, l’engine lance les tests, le lint et le build disponibles selon la permission effective, puis évalue les critères. Les résumés, fichiers, diffs, résultats et erreurs de chaque tâche alimentent une mémoire de run partagée ; seuls les éléments utiles aux tâches suivantes sont transmis. En cas d’échec, les sorties utiles sont renvoyées au worker dans une nouvelle tentative bornée, conservée dans la session enfant.
5. Après deux échecs de vérification, un résultat d’interface inattendu, une décision de design non tranchée ou une demande d’intervention, le planner reçoit l’état et décide de réviser/compléter le plan. Il ne modifie jamais le code.
6. Une tâche longue émet des rapports d’étape. À la fin, l’orchestrateur synthétise les tâches, vérifications, fichiers/diffs, erreurs, confiance et coût mesuré.

## Réglages

Dans **Settings → Orchestrator** : activation (off par défaut), mode libre entre providers ou même provider, provider/modèle/compte et effort du planner, provider/modèle/compte et effort de l’executor, executor de repli, nombre maximal de tentatives, validation humaine du plan, et plafonds de tokens et de durée. Les choix de modèles et comptes viennent des catalogues et comptes détectés sur l’appareil ; aucun catalogue de modèles n’est codé en dur.

Pour une conversation, l’utilisateur peut remplacer le planner globalement configuré. Les réglages globaux et les surcharges sont validés contre le catalogue courant au démarrage ; un modèle devenu indisponible produit une erreur explicite et n’est pas remplacé silencieusement.

## Isolation et permissions

La permission effective active de la conversation est la source de vérité, et non le réglage global de l’orchestrateur ou une permission mémorisée au début du run. Le planner adapte le plan à cette permission. Chaque tâche déclare le niveau minimal requis ; son worker hérite de la permission effective de l'orchestrateur, identique à celle de la conversation (plein accès si la conversation l'a). Avec une permission en lecture seule, le planner ne crée que des tâches de lecture, diagnostic et recommandations, et aucun worker ne peut modifier le worktree. Si une tâche nécessaire exige davantage que la permission active, elle reste bloquée et l’UI demande à l’utilisateur de modifier la permission ; l’orchestrateur ne l’élève jamais lui-même. Après toute modification de permission, le plan est revalidé avant de reprendre.

Chaque tâche a un worktree distinct. Le planner ne reçoit pas de session d’écriture. Les workers n’héritent ni des secrets de contexte, ni des outils MCP, ni d’options sandbox propres à un provider sauf prise en charge explicite. Le résultat rapporte les fichiers et diffs issus du journal de run existant.

## Exception modèles identiques

Si planner et executor ont exactement le même provider, modèle et effort, le planner reste en lecture seule et produit une tâche unique de dispatch direct. Cela conserve le principe de séparation planner/worker au prix d’un tour de planification supplémentaire ; aucune exécution directe en écriture par le planner n’est autorisée.

## Hors phase 1

Exécution parallèle, plusieurs workers simultanés, arbre de sous-agents, routage automatique par quota/coût/profil, et transfert ou application automatique des diffs dans le checkout principal.

## UI des sessions

- La session parente représente l’orchestrateur et garde son transcript normal pour la demande, les rapports d’étape et la synthèse finale.
- Les sessions enfants d’exécution apparaissent sous leur parent dans la sidebar, avec le même traitement visuel que les lignes de subagents existantes : titre de tâche, état et sélection.
- Sélectionner une session d’exécution l’ouvre comme une session normale. Son transcript montre le prompt réellement envoyé et les réponses du worker ; il ne passe pas par le panneau read-only de subagent qui projette un run journal.
- Overview liste les exécutions et leur état. Un clic ouvre la session enfant correspondante et donc son transcript complet.
- Aucun transcript enfant n’est copié dans le parent. Le parent reçoit uniquement les rapports d’étape et la synthèse de l’orchestrateur.
- La mémoire partagée reste limitée au run : résultats structurés, résumés et chemins/diffs déjà produits par ses tâches. Elle ne devient pas une mémoire projet globale et n’inclut pas de secrets.

## Critères de validation

- Les réglages sont désactivés par défaut, persistés et rechargés ; modèle et compte doivent exister dans les catalogues détectés.
- Le plan JSON invalide ou ses dépendances inconnues sont refusés avant tout dispatch.
- Les tâches sont dispatchées une par une dans un worktree dédié ; échec de création ou de dispatch ne perd pas le plan.
- Les outils de vérification disponibles s’exécutent, les échecs sont transmis au worker et les tentatives restent bornées.
- Deux échecs de vérification déclenchent un retour au planner ; le planner n’a aucune capacité d’écriture.
- Les plafonds de durée et tokens arrêtent le dispatch et la boucle de retry avec un état explicite.
- Une tâche ne reçoit jamais plus que la permission effective de la conversation ; une baisse de permission bloque les tâches incompatibles avant leur dispatch.
- Les tâches suivantes reçoivent les résultats pertinents des précédentes, sans contenu secret ni transcript intégral non pertinent.
- La validation de plan peut bloquer, accepter ou rejeter le premier dispatch.
- L’UI montre plan, état, provider/modèle, coût connu et synthèse ; l’absence de coût mesurable reste indiquée comme inconnue.
- Les exécuteurs sont des sessions enfants standards, visibles sous la session orchestrateur dans la sidebar ; cliquer ouvre leur transcript normal, avec prompt et réponses.
