# Adaptation `span_first` pour matchID

Track principal D. La voie a relève aussi du Track A. Branche
`fix/span-first-2812`, base `bf95335f`. La lane Sol prend en charge le code,
les tests et la qualification locale. Le conducteur prend en charge la
revue et l’intégration.

La finalité est de servir le gabarit dataprep avec les résultats et scores de
l’oracle ES 8.6.1. Le plan Opus `tmp/plan-corrige-spanfirst-2812.md` et sa
confirmation Neon régissent les portes. La voie a relit les candidats au
départage et la voie c sert de référence. La voie b et les autres opérateurs
span restent hors périmètre.

## Travail et portes

- [x] Corriger le bras manquant dans `collect_term_groups`. Le
  `cargo check -p surch-api --locked` a réussi le 29 décembre.
- [x] Lots 1 et 2, réunis dans un commit local. Vérifier le DSL, le mapping,
  la persistance, le score et l’enveloppe `_msearch` en mémoire et sur disque.
- [x] Lot 3. Mettre en œuvre la voie a et les compteurs. Vérifier la parité
  bit à bit avec la voie c, la concurrence et SciFact.
- [ ] Lot 3. Rejouer les 920 requêtes sur le corpus matchID figé. La copie
  locale du volume kiri a été supprimée le 18 décembre. Cette porte reste
  ouverte pour la qualification sur VM.
- [x] Lot 4. Rejouer le gabarit local en double casse, formes N et D,
  sur 10 000 actes INSEE et sur les corpus de 60 000, 240 000 et
  240 000 denses. Vérifier la variante de mapping `deaths.yml` et publier
  les latences et le RSS.
- [ ] Lot 4. Sur ES 8.6.1, vérifier les cas sémantiques et comparer les
  scores, `max_score`, totaux et top-10 du gabarit. Aucune image ES locale
  au dernier `docker images`. Les résultats différentiels restent
  `unverified`.
- [ ] Lot 4. Valider les seuils p50/p95 sur une mesure appariée avec des
  binaires release et une enveloppe de ressources identique.
- [x] Remplacer le commit de départ `a871ada4` par la livraison conjointe
  des lots 1 et 2. La revue et l’intégration restent ouvertes.

## Points d’oracle et limites

- Le job `162484367447` du run `52519299418` fixe les réponses ES 8.6.1
  pour les 30 cas sémantiques. Il relève huit écarts Surch sur `aeb792d2`.
  Pour `trailing-stop`, ES ajoute le stopword terminal à la position avant
  le saut inter-valeur. Le deuxième `martin` contribue à partir de `end=103`.
- En multi-index, une erreur de mapping span sur un index fait échouer toute
  la requête Surch. Le motif 400 est propre à Surch. Le gabarit matchID
  cible un seul index.
- Surbrillance partielle pour les spans. Les clauses `match` sur les
  champs frères produisent leurs fragments.
- La relecture positionnelle utilise un écart fixe de 100 entre valeurs.
  Le paramètre configurable reste hors périmètre.
- La voie a revérifie les positions sous la garde de scoring. Sur la voie
  générale, une publication après la validation de mapping peut encore
  introduire un terme sur un champ sans positions (écart 2.6).
- La qualification vise le gabarit, avec une réserve sur le mapping de
  production `matchid` absent des sources disponibles.

## Preuves locales

Le log `tmp/spanfirst-2812/lot2-search.log` reproduit E0004 sur l’état de
départ. Après correction, `cargo check -p surch-api --locked` a terminé en
1 min 17 s. Le 29 décembre, le disque a franchi 42 Gio libres. Le nettoyage est
resté limité aux produits de build `debug/` de `.cargo-target-shared`.
La reprise a utilisé le plancher swarm de 40 000 Mo. `cargo fmt --all --
--check` et `cargo clippy -p surch-api` passent. Clippy signale un
avertissement présent aussi sur `origin/main` dans `bulk_bench.rs`.
Tests ciblés avec `--locked` : span 5/5 avec `SURCH_POSTINGS_DISK=0`
et 5/5 avec `SURCH_POSTINGS_DISK=1`, dont la garde sans parcours complet
sur les deux stockages. Persistance 7/7, mapping 29/29, score L7 14/14,
parité avec le score figé 1/1 (1 200 comparaisons). Les cas d’oracle
restants attendent une image ES locale, absente de `docker images`.

Lot 3 : 12/12 tests span par mode de postings. La suite couvre 120
comparaisons voie a/voie c, rang et bits f32 inclus. Elle vérifie le
départage des égalités, les lectures réutilisées et la publication
concurrente. La voie a décline si l’analyse peut produire plusieurs
occurrences de même terme en première position.

Le Clippy workspace strict signale deux lints présents sur `origin/main`.
La même commande passe avec `-A clippy::unnecessary_unwrap -A
clippy::useless_conversion`. SciFact traite 300/300 requêtes sur l’image
`sha-64565bd` et la branche, avec `NDCG@10 = 0,6537`, `Recall@10 =
0,8033` et zéro page vide des deux côtés. Les mesures d’ingestion entre
l’image de référence et le binaire de développement sont indicatives.

Lot 4 : 5 760/5 760 comparaisons locales bit à bit, à raison de 240
requêtes pour chacune des 24 combinaisons de corpus, forme, mapping
et casse. Les 2 880 requêtes en majuscules ont le même résultat que
la clause omise, avec zéro relecture de départage. Tous les items sont
servis par `topk_exact_bool`, sans parcours complet. Les contrôles en
minuscules détectent des changements en forme D si la clause est omise
ou remplacée par `match`.

Le [harnais de qualification](../scripts/matchid/span-first-qualification.mjs)
construit le gabarit en donnant un ordre déterministe aux éléments du
nom composé. En mode Surch seul, il prend un fichier NDJSON (gzip accepté)
et le mode facultatif `dense`. Avec une URL ES 8.6.1, il rejoue les 30 cas
sémantiques et les contrôles de casse sur des documents inventés. Une
divergence de statut, de type d’erreur, de total, d’identifiant ou de bits
de score fait échouer le job. Les rangs à score égal peuvent permuter
dans le top-10, qui contient tous les hits de ce petit corpus.
Les mesures désactivent le cache de réponse et l’inclusion de `_source`
dans les résultats.

Les latences p50/p95/p99/max par lot de 20 et le RSS pic/final sont
consignés dans `tmp/spanfirst-2812/qualification.md`. Sur les 240 000
documents denses, le p95 en majuscules augmente de 13,3 % en forme N et
de 12,9 % en forme D avec le mapping dataprep. Les mesures sont en
profil de développement, après échauffement et en ordre ABBA. La porte
de performance reste ouverte.

## Reprise de la PR #120

- [x] Temps 0 (`8b0e3397`). Produire un META v6 valide avant de forger les
  versions futures. Le test précédent réétiquetait des octets v5 en v6.
  Suite `persistence.rs` complète, 17/17.
- [x] Temps 1 (`ac8b0251`). Vérifier `MARTIN` à `size: 2` contre la clause
  omise, avec deux hydratations et zéro relecture de départage.
- [x] Temps 2 (`45051af4`). Retirer le contrôle de scoring déjà effectué
  par `set_batch_slot`.
- [x] Temps 3. Ajouter les jobs de comparaison ES et de mesure release
  ABBA dans `.github/workflows/span-first.yml`. Le job de mesure compare
  `96579bc6` et `45051af4` sur 60 000 documents denses inventés, par forme
  N et D en majuscules. Il publie les mesures et le résumé Markdown.
  YAML, blocs Bash et syntaxe Node vérifiés localement. Sur des doubles HTTP,
  une divergence de score donne un code non nul et les huit passages ABBA
  produisent les données et le résumé attendus.
- [ ] Vérifier les suites span, score et msearch ainsi que Clippy sur la
  révision corrigée. La compilation locale a été interrompue sous
  40 000 Mo libres et le cache Cargo partagé a été vidé.
- [x] Corriger les huit écarts du job ES dans le parsing span, la validation
  des positions et la relecture des valeurs multiples. Le comparateur du
  harnais vérifie déjà l’unicité des identifiants des deux réponses.
- [x] Vérifier les 30 cas et les contrôles de casse après le push du conducteur.
  Le [run `52521355097`](https://github.com/rhanka/surch/actions/runs/52521355097)
  passe sur `27484bb0`.
- [x] Relever les verdicts du premier run. Le job de mesure release
  `162484367036` réussit et le job d’oracle `162484367447` échoue.
  Le statut de merge de la PR #120 reste ouvert.
- [x] Ajouter le job release `main` contre le HEAD de la PR entière pour
  les requêtes sans `span_first`. Le job résout les deux SHAs en CI et
  rejoue les 60 000 documents inventés avec le mapping dataprep, d’abord
  en forme D, puis en forme N. Chaque forme suit ABBAABBA, avec un serveur
  neuf par passage, 240 requêtes d’échauffement et 480 mesurées par lots
  de 20. Budget CI estimé à 15–25 min, délai maximal de 25 min.
  YAML, blocs Bash et syntaxe Node vérifiés. Sur des doubles HTTP, les
  16 passages utilisent le même corpus et des requêtes sans span. Les
  médianes, les min/max et le détail au seuil de 5 % sont vérifiés, ainsi
  que les huit passages du mode P2-2.
- [ ] Après le push du conducteur, relever la médiane et le min/max des p95
  par ref dans l’artefact `span-first-main-pr-release`. Si la hausse de la
  médiane dense atteint 5 %, examiner les passages concernés avant de
  présenter la fusion de la PR #120. Aucun build Rust local pour cette reprise.
