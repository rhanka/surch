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
- [ ] Lot 4. Exécuter l’oracle ES avec le corpus INSEE local, les deux casses,
  les formes N et D et la variante de mapping `deaths.yml`. Publier les
  mesures de latence et de RSS par forme et par taille.
- [x] Remplacer le commit de départ `a871ada4` par la livraison conjointe
  des lots 1 et 2. La revue et l’intégration restent ouvertes.

## Points d’oracle et limites

- `unverified` sur ES pour `bool` et `object` comme types de champ, une clause
  obligatoire sans correspondance face à un span sans positions, les
  valeurs fractionnaires de `end`, le message sans `match`, `_name`, l’alias
  `term` et la position d’un stopword final avant la valeur suivante.
- En multi-index, une erreur de mapping span sur un index fait échouer toute
  la requête Surch. Le motif 400 est propre à Surch. Le gabarit matchID
  cible un seul index.
- La relecture positionnelle utilise un écart fixe de 100 entre valeurs.
  Le paramètre configurable reste hors périmètre.
- La validation du mapping et le scoring ouvrent deux lectures. Une publication
  entre les deux peut introduire un terme sur un champ sans positions après le
  contrôle et produire une réponse 200. La validation sous la même garde
  de lecture reste à établir.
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
