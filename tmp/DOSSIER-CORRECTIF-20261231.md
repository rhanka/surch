# Dossier correctif surch — essai b3-32 du 31/12/2026

Dossier de conception : aucun code modifié, aucune compilation. Révisé le 31/12/2026 après la validation
indépendante (`tmp/VALIDATION-NEON-20261231.md`, NO-GO), puis amendé après la relecture ciblée du même jour,
12:18Z (NO-GO sur §2.4, §2.5, §3.5 et §3.6). Le résumé, 25 lignes au plus, est en §8.

**Comment lire les preuves**

- Les fichiers cités sont ceux du moteur mesuré, commit `d45c0f5`. Pour vérifier une ligne :
  `git show d45c0f5:<chemin> | sed -n '<ligne>p'`. L'arbre de ce worktree (`7ec658ca`) est plus ancien, ses
  numéros de ligne diffèrent. Chaque référence surch a été relue à ce commit pour cette révision.
- Les temps et relevés mémoire viennent du diagnostic (VM b3-32). Un « relevé local du plan » est une mesure
  Docker consignée dans `plan/mvp-matchid.md` : un repère, pas un résultat de campagne.
- « Calcul » : taille des fichiers de la sauvegarde multipliée par le format lu dans le code. La VM est
  détruite, ces chiffres n'ont pas été relus dans l'index.
- « Hypothèse » : non prouvé, à confirmer par une mesure.
- Unités : 1 Mo = 10⁶ octets, 1 Mio = 1 048 576 octets. 4608 Mio = 4,83 Go ; 1 Gio = 1,07 Go.

| Nom court | Emplacement |
|---|---|
| `state.rs`, `state_*.rs`, `search.rs`, `search_*.rs`, `count.rs`, `stats.rs`, `cat.rs`, `index.rs`, `lib.rs`, `error.rs` | `crates/surch-api/src/` |
| `postings.rs`, `postings/…`, `mapping.rs`, `document_index.rs`, `document_index/…` | `crates/surch-index/src/` |
| `ci.yml`, `es-oracle.yml` | `.github/workflows/` |
| `l7-score-parity-gate.md` | `docs/wp-d-matchid/` |
| `*.java` | sources publiques : Elasticsearch 8.6.1, Lucene 9.4.2, Jackson 2.14.1 |
| `deces_dataprep.yml`, `recipes.py`, `deces-backend/…` | dépôts matchID, hors surch |

---

## Révision post-validation Neon

Les 11 constats sont traités : 10 levés, 1 arbitré (P0-3). « Levé » veut dire que la conception répond au
constat ; rien n'est codé ni mesuré. Une nouvelle validation reste à faire avant de coder.

### Constats P0

**P0-1, conversion des entiers : levé** (§2.4, §2.5)

- *Miroir `_source` (`search.rs:17082`)* : la conversion se fait dans l'analyseur du champ, que l'index, le
  miroir, les types de valeurs et les requêtes partagent déjà. Rien n'est dupliqué.
- *`FieldType` absent de `KindTracker` et `OwnedKindTracker`* : l'analyseur rangé dans leurs tuples porte
  désormais le type. Les champs `float`, `double` et `keyword` ne sont pas touchés.
- *`parse_scalar_query_text`, `field_value_factor`, `Value::Array`, `SortMissing::Value`* : traités un par un
  dans le tableau des sites (§2.4).
- *Règle de conversion* : écrite par type, avec bornes, négatifs, `NaN`, infinis et chaînes numériques.
- *Anciens segments* : format de segment v3. Le nouveau binaire refuse d'ouvrir la sauvegarde du 31/12.
  L'étape A se joue donc avec l'image `d45c0f5` seule.

**P0-2, documents morts et `_forcemerge` : levé** (§3.5, §3.6)

- *`docs.deleted` bloqué* : un compteur de morts non purgés, par segment, enregistré en v3. Il revient à 0
  après purge.
- *`plan_expunge` non idempotent* : il teste ce compteur. Un second appel ne réécrit rien.
- *`has_tombstones` verrouillé* : un second indicateur, propre aux listes de documents, retombe à faux après
  purge et rouvre les lectures rapides.
- *Contrat de la route* : paramètres, alias, commit du manifeste, réponse, erreurs et jauges sont fixés.

**P0-3, cible « moins de 1 Gio » : arbitré, sans contestation** (§1.5 à §1.7)

- *Critère immédiat* : l'étape B, ≈ 1,5 Go à l'ouverture sous 4608 Mio, moitié de la mémoire d'Elasticsearch.
- *Moins de 1 Gio* : lot C postérieur, conçu en entier. La pointe de 0,61 Go disparaît en ne gardant que
  36 octets du dictionnaire. La mémoire en service passe d'anonyme à fichier par `mmap`.

### Constats P1

**P1-1, 95e centile : levé** (§2.7). Aucune promesse ≤ 1,05 fois Elasticsearch avant mesure. L'analyse intègre
le surcoût de `SURCH_IDMAP_DISK` et le verrou des documents morts. La forme en chaîne de `AGE_DECES`, non
exclue sur le corpus réel, est écrite comme condition de l'objectif sur la ligne 836.

**P1-2, notes : levé** (§3.1, §3.4, §3.7). L'affirmation sur les `.raw` vides est retirée. Un seul segment est
exigé des deux côtés. Le chiffre « 37 sur 38 » est sourcé par déduction. Les écarts résiduels connus sont
listés. Un autre chiffre est corrigé : 279 recherches sans note calculée sont établies, pas 290.

**P1-3, tests : levé** (§4)

| Test | Changement |
|---|---|
| T1a | Vérifie la borne de fusion complète et huit scellements en parallèle, pas seulement le régime établi. |
| T1b | Vérifie les deux variables dans le `Dockerfile`. Seuils mémoire tirés des fichiers produits, calibrés avant de bloquer, dans une tâche séparée. |
| T2a | Compteur remis à zéro entre les deux passes. Couvre `_count`, tri, `8.5`, `-8.5`, tableaux, et la non-régression `double`, `float`, `keyword`. |
| T2b | Bloque sur le chemin servi, de façon déterministe. Garde de temps souple à 3 fois. |
| T2c | Seuils de temps retirés de la CI partagée, réservés à la VM. |
| T3a | Scellement avant les réécritures. Nouveau test HTTP de `_forcemerge`. |
| T3b | `b1_oracle` enchaîne `_refresh`, réécritures, `_forcemerge`, `_refresh`. Nouvelle passe sur les âges à virgule. |

**P1-4, risques : levé** (§1.7, §2.5, §3.8, §5.2). Ajoutés : +0,61 Go par accès à l'identifiant, sauvegarde du
31/12 illisible par le nouveau binaire, pic disque et délai HTTP de `_forcemerge`, seuils de 32 Mio dans
`deploy/bench-local`, âges en chaîne.

### Constats P2

- **P2-1, références et unités : levé.** `postings/persist.rs:126`, ratio de 121, Mo et Mio séparés, chemins
  complets des tests modèles, `state.rs:12122-12128`.
- **P2-2, `Dockerfile` : levé** (§1.5). Les variables vont sur la ligne 144. La ligne 145 ne change pas.
- **P2-3, second correctif : levé** (§2.6). Les trois gardes sont écrites, plus une remise à zéro que le code
  actuel ne fait pas.
- **P2-4, documentation périmée : levé** (§5.2).

### Points où cette révision s'écarte du verdict

1. **La borne de fusion vaut 58,90 Mio, pas 61,5 Mio.** Le verdict a lu en Mio une valeur en Mo (61,76 Mo).
   Avec huit scellements en parallèle, elle monte à 70,43 Mio. Le choix de 128 Mio tient.
2. **`has_tombstones` ne peut pas être relâché en bloc après purge.** Les fusions ne nettoient pas les listes
   de préfixes : des documents morts réapparaîtraient dans les recherches par préfixe (§3.5).
3. **Le dictionnaire des identifiants se contrôle sans `mmap` ni nouveau champ de format** : `fst::Map::new`
   ne lit que 36 octets (§1.6).
4. **Le surcoût de 0,61 Go vient aussi de certaines recherches**, pas seulement de `_doc` et `_mget` (§1.7).
5. **Il manquait un site de conversion** : le comparateur de tri, qui lit `_source` directement
   (`search.rs:8052`, `17612-17613`).
6. **`missing: 87.0` n'est pas traité comme manquant** : il s'affiche `87.0` au lieu de `87`
   (`search.rs:17794-17802`). Le correctif reste nécessaire.
7. **`max_num_segments=1` ne suffit pas toujours côté Elasticsearch**, qui peut garder des suppressions
   récentes (§3.7).
8. **Deux des scripts à aligner écrivent `32 * 1024 * 1024`** et non `33554432`. Une cible distincte de 17 Mio
   existe aussi (§5.2).

### Amendements après la relecture ciblée (31/12, 12:18Z)

Les 13 points de cette relecture sont levés ou tranchés. Le code cité a été relu à `d45c0f5`. Rien n'est codé.

| Point | Où | Réponse |
|---|---|---|
| P1-A1 | §2.4, sites ; §4.2 | `_count` compare les termes convertis (`count.rs:479-517`). T2a couvre `terms` et `bool.must` mixte. |
| P1-A2 | §2.4, « Valeur absente, valeur refusée » ; §4.2 | Effet fixé lecteur par lecteur. `"   "` est refusée. |
| P1-A3 | §2.4, « Compteur de refus » ; §4.2 | Un seul site, à l'écriture. Chaque élément refusé d'un tableau compte. |
| P1-A4 | §2.5, « Pas d'index mêlant v2 et v3 » ; §4.2 | Le premier commit réécrit les `.seg` v2 en v3. Deux indicateurs, `has_v1_segments` et `has_v2_segments`. |
| P2-A1 | §2.4, « Plage des entiers nus » ; §4.2 | `byte` et `short` la contrôlent. L'asymétrie reste pour `integer` seul, documentée. |
| P2-A2 | §2.4, « Cas limites » ; §4.2 | Zéro négatif, `+87`, 2⁶³, −2⁶³ et exposants extrêmes fixés. |
| P2-A3 | §2.4, « Côté requête » ; §4.2 | Résultat écrit pour chaque forme, texte blanc et hors plage compris. |
| P2-A4 | §2.4, écarts restants | Un sous-champ entier agrégé garde une clé texte. T2a n'en agrège pas. |
| P0-B1 | §3.5, « Segments v1 et v2 » ; §4.3 | Valeur prudente calculée à l'ouverture, sur la portée réelle du segment. |
| P0-B2 | §3.5, compteur et indicateurs ; §4.3 | Seul un bit réellement effacé compte. Les sites oubliés sont ajoutés. |
| P1-B1 | §3.6 ; §4.3 | Deux voies de fusion, cas limites, reprises, HTTP et jauge fixés. |
| P2-B1 | §3.5, « Segments v1 et v2 » ; §4.3 | Le champ n'est écrit qu'en v3. Contrôle d'intégrité à la lecture. |
| P2-B2 | §4.3, « Tests existants à adapter » | Tests répartis entre les deux indicateurs. |

La relecture du code a ajouté cinq précisions que le verdict ne demandait pas :

1. **Prendre la petite voie de fusion ne suffit pas** : elle lit la fin de la grande fusion avant de prendre
   son tour. Elle doit la relire après (§3.6).
2. **La fusion en série sort avant de recalculer les indicateurs** quand aucune mort n'attend (§3.5).
3. **Elasticsearch refuse `only_expunge_deletes=true` avec tout `max_num_segments` autre que −1**, pas seulement
   avec une valeur positive (§3.6).
4. **`" 87 "` en `long`** : Elasticsearch rejette ces espaces, surch les accepte (§2.4).
5. **Un index v2 peut contenir `40000` en `short` sous le type « entier »** : pour `byte` et `short`,
   l'ouverture contrôle aussi la plage (§2.5).

---

## 0. Ce que le dossier établit

| Sujet | Cause | Correctif |
|---|---|---|
| Démarrage | L'index du 31/12 dépasse le plafond de 32 Mio des preuves d'intégrité : ≥ 46 segments sur 93 gardent leurs tables en RAM (≈ 1,8 Go). Les deux réglages « sur disque » manquaient au lancement (≈ 1,6 Go). Il fallait les deux pour dépasser 4608 Mio. | Plafond à 128 Mio, deux réglages activés dans l'image, index reconstruit : ≈ 1,5 Go. Descendre sous 1 Gio est un lot séparé (§1.6). |
| Recherche 836 | L'âge au décès arrive en `87.0` sur un champ entier. Surch refuse alors l'agrégation rapide et relit les 29,36 M documents. La tolérance aux fautes n'est pas en cause. | Convertir ces valeurs en entiers dans l'analyseur du champ, avec un nouveau format de segment (§2.4, §2.5). |
| Notes | 159 812 documents réécrits comptent encore dans les statistiques, en quantité différente dans chaque moteur. | Compter les morts non purgés, ajouter `_forcemerge`, fusionner en un segment des deux côtés avant de comparer (§3.5 à §3.7). |

Les essais du 29/12 ne pouvaient pas montrer les deux derniers défauts : leur corpus n'avait ni âge en `87.0`,
ni champ `PAYS_DECES`, ni document réécrit. Pour le démarrage, l'état de l'index du 29/12 n'a pas été conservé
(`unknown`).

---

## 1. Démarrage : arrêt par manque de mémoire à 4608 Mio

### 1.1 Quel changement a cassé le démarrage

**Aucun changement de code n'en est la cause.** Entre l'image du 29/12 (`a4e20efd`) et celle du 31/12
(`d45c0f5`), les fichiers qui chargent l'index et exécutent les recherches sont identiques, empreinte git à
l'appui : `document_index.rs`, `document_index/persist.rs`, `postings.rs`, `search.rs`, `state_doc_values.rs`,
`search_doc_values_aggs.rs`, `crates/surch-api/src/persist.rs`, `crates/surch-search/src/scoring.rs`. Dans
`state.rs`, 7 lignes changent, sur l'attente des recherches.

Les six commits de l'intervalle, hors fusions (`e0de5c0c`, `be00264c`, `65f9a62b`, `2d6ff734`, `f4265ec3`,
`5797ff3e`) portent sur la file d'attente HTTP, des tests et un réglage de l'allocateur mémoire
(`Dockerfile:145`). Ce dernier rend la mémoire plus vite : il n'aggrave pas le démarrage.

**Ce qui a changé, c'est l'index chargé, et peut-être les réglages de lancement :**

| | 29/12 (démarre) | 31/12 (arrêté 2 fois sur 2) |
|---|---|---|
| Documents visibles | 28 917 511 | 29 357 141, plus 159 812 réécrits |
| Corpus | synthétique, sans doublon, âges entiers | sortie réelle de dataprep |
| Ingestion | 1 envoi à la fois, 1 518,8 s | 30 envois parallèles, 504,5 s |
| Sauvegarde | `unknown` | lancée 38 s après l'ingestion, fusions non finies |
| Segments | `unknown` (non relevé) | 93 : 3 gros et 90 petits (calcul) |
| Fichiers | `unknown` | 348 objets dans la sauvegarde, 16,59 Go ; `source.dat` 4,00 Go, `ids` 1,32 Go, `meta` 0,72 Go |
| Format des fichiers | même code, donc même format | même code, donc même format |
| `SURCH_IDMAP_DISK`, `SURCH_PREFIX_DISK` | `unknown` | absents |

Les réglages seuls n'expliquent pas l'écart. Un index comparable de 28,9 M documents se rouvrait à 1,90 Go
sans la table d'identifiants sur disque et à 1,16 Go avec (`plan/mvp-matchid.md:660-662`, relevé local du
plan). Dans les deux cas il tenait sous 4608 Mio.

### 1.2 Mécanisme

1. Surch garde en RAM des empreintes qui prouvent l'intégrité des listes lues sur disque. Leur total est
   plafonné à **32 Mio par index** (33,55 Mo) : `postings.rs:39`, constante sans réglage, introduite par
   **`2d5f6c9c` le 28/07/2026**.
2. Quand un champ ne tient plus dans le plafond, `postings.rs:1804-1805` renvoie vers
   `keep_term_directory_resident` (`postings.rs:1699-1711`) : ses tables de termes restent en RAM. Ce dossier
   les dit « en repli ». Le repli évite ≈ 0,3 octet d'empreinte par terme et coûte 36 octets par terme, soit
   ≈ 121 fois plus.
3. Cet état est enregistré avec le segment, puis relu tel quel à la réouverture (`postings/persist.rs:126`,
   `155`, `179`, `191`).
4. Il dure jusqu'à la prochaine fusion du segment. Or un index restauré garde sa disposition :
   `state_merge_lane.rs:606-611`.
5. L'index du 31/12 demandait ≈ 40 Mo d'empreintes pour 33,55 Mo autorisés (calcul). Les segments construits
   après épuisement du budget sont tous en repli.

La signature du repli est visible dans la sauvegarde. Chaque segment a trois fichiers : `.seg` (état chargé en
RAM), `.pst` (listes de documents) et `.sub` (colonnes des sous-champs). On compte 46 fichiers `.seg` de
≈ 44,9 Mo à côté de 39 fichiers de ≈ 10,6 Mo. L'écart donne 1,069 M termes par segment. Les fichiers `.pst`
donnent 1,082 M par une autre voie : accord à 1,2 %.

### 1.3 Mémoire par structure à l'ouverture (calcul)

| Structure gardée en RAM | Code | Octets par document | Total |
|---|---|---|---|
| Tables de termes en repli (46 segments, sans doute 50) | `postings.rs:1699-1711` | 60 à 64 | **1,77 à 1,88 Go** |
| Table des identifiants | `state.rs:3306`, appel `12117` | 45 | **1,32 Go** |
| Dictionnaires de termes (FST) | `postings/persist.rs:115-117` | 38 | **1,11 Go** |
| Longueurs de document (`doc_len_dense`) | `document_index/persist.rs:395` | 11 | 0,32 Go |
| Listes de préfixes | `document_index/persist.rs:828` | 8 à 12 | 0,24 à 0,35 Go |
| Empreintes et documents vivants | `postings.rs:39`, `document_index/persist.rs:386` | 1 | 0,04 Go |
| Codes des sous-champs | `document_index.rs:1905-1906` | 0 | vidés dès l'écriture sur disque |
| `source.dat`, `.pst`, `.sub` | lecture à la demande | 0 | comptés en mémoire fichier |
| **Total** | | **163 à 171** | **4,81 à 5,02 Go** (plafond 4,83 Go) |

Ce total concorde avec les relevés : l'anonyme atteint 4,82 Go et le chargement n'est pas fini. L'ordre du
code l'explique aussi. L'empreinte des fichiers est vérifiée d'abord (`state.rs:12043`, phase 1 du
diagnostic), puis viennent les préfixes, les segments, et enfin les identifiants (`state.rs:12114-12118`).
Avant les identifiants, le total n'est que de ≈ 3,5 à 3,7 Go : l'arrêt tombe donc pendant cette dernière
étape.

**Chacune des deux causes, seule, laissait démarrer :** ≈ 3,1 Go sans repli et sans les deux réglages,
≈ 3,35 Go avec repli et avec les deux réglages.

### 1.4 Historique du chemin de chargement

| Commit | Date | Effet |
|---|---|---|
| `490ab607` | 03/07 | Listes de documents lues sur disque (`SURCH_POSTINGS_DISK`) |
| **`2d5f6c9c`** | **28/07** | **Plafond de 32 Mio et repli en RAM : le mécanisme en cause** |
| `24ab61a9` | 15/11 | Enregistrement et réouverture des segments |
| `0cb29f50`, `5f2ed1fb` | 06/12, 08/12 | Tables inutiles retirées de la RAM (lots M1, M2) |
| `3308410a`, `ecd3afb7` | 08/12 | Préfixes sur disque, `SURCH_PREFIX_DISK=1`, désactivé par défaut (M3) |
| `b1026dc0` | 08/12 | Identifiants sur disque, `SURCH_IDMAP_DISK=1`, désactivé par défaut (M4) |

Tous sont antérieurs au 29/12. Deux garde-fous existaient et n'ont pas été appliqués le 31/12 :

- `plan/p2-segmented-postings.md:119-127` exige `p2_fallback_fields == 0`, sinon la campagne est invalide. La
  jauge existe (`stats.rs:140`), l'enchaînement v8 ne la lit pas.
- `scripts/bench/proto-final/plan.mjs:48-52` et `scripts/bench/bulk-acceptance.ts:41-45` décrivent les
  réglages de production, avec les deux variables. L'enchaînement v8 ne les pose pas.

### 1.5 Correctif immédiat : étapes A et B

**Critère immédiat retenu : l'index démarre sous 4608 Mio, moitié de la mémoire d'Elasticsearch.** L'objectif
« moins de 1 Gio » est traité ensuite, dans le lot C (§1.6).

| Étape | Contenu | À l'ouverture (calcul) | En pointe (calcul) |
|---|---|---|---|
| A. Sans code | Sauvegarde du 31/12, **image `d45c0f5` seule**, avec `SURCH_IDMAP_DISK=1` et `SURCH_PREFIX_DISK=1` | ≈ 3,35 Go | ≈ 4,0 Go |
| **B. Correctif** | Plafond à 128 Mio, deux réglages dans l'image, index reconstruit | ≈ 1,5 Go (93 segments) | ≈ 2,1 Go |
| B, puis fusion complète | `_forcemerge?max_num_segments=1` avant sauvegarde (§3.6) | ≈ 1,0 à 1,1 Go | ≈ 1,6 à 1,7 Go |
| C. Lot séparé | §1.6 | ≈ 0,4 Go | sans pointe connue |

Repère mesuré, relevé local du plan sur 28,9 M documents. Avec les identifiants sur disque, l'index se
rouvrait à 1,16 Go et finissait la charge entre 1 182 et 1 244 Mio d'anonyme (`plan/mvp-matchid.md:660-667`).
Avec les deux réglages, la charge passait sous une limite de 1 536 Mio (`plan/mvp-matchid.md:677-686`).
L'étape B garde donc une marge large sous 4608 Mio.

**Contenu de l'étape B**

1. **`postings.rs:39` : 32 → 128 Mio.** Une fusion complète réserve jusqu'à 58,90 Mio, et 70,43 Mio avec huit
   scellements en parallèle (§4.1). 64 Mio ne suffit donc pas. La RAM n'augmente que des empreintes réellement
   produites, ≈ 40 à 62 Mo.
2. **`Dockerfile:144` : ajouter `SURCH_IDMAP_DISK=1 SURCH_PREFIX_DISK=1`** sur cette ligne, avant la barre
   oblique inverse. **Ne rien ajouter à la ligne 145** : `ci.yml:87` en extrait `_RJEM_MALLOC_CONF` avec une
   expression ancrée en fin de ligne. Un ajout ferait échouer la tâche `test`.
3. **Reconstruire l'index.** Relever le plafond ne répare pas une sauvegarde existante : un segment en repli
   doit être réécrit.
4. **Redémarrer après la construction.** Les deux réglages n'agissent qu'à la réouverture, sur des tables de
   plus de 256 Kio (`state.rs:3015-3053`). L'ingestion elle-même n'en profite pas.
5. **Aligner les scripts et la documentation** qui citent 32 Mio (§5.2).

### 1.6 Lot C : moins de 1 Gio

**Critère : anonyme sous 1 Gio (1,07 Go) pendant l'ouverture, après l'ouverture et en service, hors requêtes
en cours.** Ce lot suit l'étape B et ne la bloque pas.

| Sous-lot | Contenu | Effet (calcul) |
|---|---|---|
| C1 | Supprimer la pointe d'ouverture | −0,61 Go en pointe |
| C2 | Lire le dictionnaire des identifiants par `mmap`, en lecture seule | 0,61 Go passent d'anonyme à fichier après un accès par identifiant |
| C3 | Lire de même les dictionnaires de termes des segments | −1,11 Go d'anonyme pour 93 segments |

**C1, sans `unsafe` ni changement de format.**

- Aujourd'hui, `state.rs:3369-3375` charge le dictionnaire entier (≈ 0,61 Go) pour appeler `fst::Map::new`,
  puis le libère.
- Ce contrôle ne lit que 36 octets, 16 en tête et 20 en fin (`fst` 0.4.7, `src/raw/mod.rs:343-406`). Il ne
  vérifie pas le contenu.
- Le fichier est déjà lu par blocs (`visit_raw`, `crates/surch-store/src/persist.rs:582-603`). Il suffit de
  garder ces 36 octets au passage et d'appliquer les mêmes contrôles.
- Le contenu reste prouvé par l'empreinte du fichier, vérifiée en fin de lecture
  (`crates/surch-store/src/persist.rs:721-732`).
- C1 ne dépend de rien. Il peut être avancé si la pointe de l'étape B gêne.

**C2 et C3, par `mmap`.** La mémoire projetée est comptée en fichier, et le noyau peut la reprendre.

- `mmap` demande un appel `unsafe`, interdit dans `surch-index` et `surch-store` (`#![forbid(unsafe_code)]`).
  Il est isolé dans une petite crate dédiée, qui n'expose qu'un type d'octets en lecture seule.
- Revue GPT obligatoire, règle `unsafe` d'`AGENTS.md`. La dépendance `memmap2`, absente de `Cargo.lock`, est à
  valider.
- L'empreinte est vérifiée une seule fois, à l'ouverture. Un fichier modifié ensuite n'est plus détecté, à la
  différence des listes de préfixes, contrôlées à chaque lecture (`document_index/persist.rs:894-904`). Un
  fichier tronqué pendant le service arrêterait le processus. Les fichiers d'une génération ne sont jamais
  réécrits : seule une intervention extérieure crée ce risque.
- Sous forte pression, les pages reprises sont relues sur disque. La latence à 1 Gio est à mesurer.

**Où le code change.** `fst::Map` accepte tout type qui rend des octets. Les deux dictionnaires passent de
`Map<Vec<u8>>` à un type commun, vecteur en mémoire ou plage d'un fichier projeté : `postings.rs:2737` pour
les segments, `state.rs:3121` et `3210-3218` pour les identifiants. Chaque fichier est projeté une fois et
reste ouvert tant que sa génération sert. La construction et la fusion gardent le vecteur.

**Preuves demandées**

| Preuve | Seuil |
|---|---|
| C1, test unitaire | Même verdict que `fst::Map::new` sur des fichiers valides, tronqués et d'une autre version |
| Pointe d'ouverture | Au plus le niveau après ouverture, plus une marge à calibrer |
| `RssAnon` pendant l'ouverture, après, puis après les 920 requêtes et un `_doc/:id` | Moins de 1,07 Go à chaque relevé |
| Réponses avec et sans `mmap` | Identiques octet pour octet sur les 920 requêtes |
| 95e centile | Pas plus haut qu'à l'étape B, en passes alternées |

Il reste ≈ 0,4 Go en RAM : longueurs de document (0,32 Go), empreintes et documents vivants (0,04 Go), divers.

**Écarté : charger chaque dictionnaire à sa première recherche**, comme le proposait la première version. Les
recherches de deces-backend touchent presque tous les champs : la mémoire remonterait dès les premières
requêtes. Un cache avec éviction rechargerait sans cesse les mêmes dictionnaires.

### 1.7 Risques et limites

| Risque | Décision |
|---|---|
| **+0,61 Go permanents** au premier accès par identifiant (`state.rs:3210-3218`). `_doc/:id` et `_mget` le déclenchent, mais aussi les recherches servies par le chemin général (`search.rs:4658`, `10318`). | Accepté en étape B : ≈ 2,1 Go, toujours sous 4608 Mio. Supprimé par C2. |
| Temps médian en hausse avec `SURCH_IDMAP_DISK` | Traité au §2.7. |
| Sauvegarde du 31/12 illisible par le nouveau binaire | Voulu, voir §2.5. |
| Écrire dans un index rouvert le reconstruit entièrement et dépasse 4608 Mio (`plan/mvp-matchid.md:674-676`) | Défaut antérieur, hors dossier. La campagne reste en lecture seule après réouverture. |
| Activation par défaut des deux réglages | À décider avec matchID. Le plan ne relève plus d'obstacle dans le code (`plan/mvp-matchid.md:699-710`). Sans `SURCH_PREFIX_DISK`, des recherches par préfixe de date sont montées à 10 Go (`plan/mvp-matchid.md:711-715`). |

Sur le premier risque, deces-backend n'appelle ni `_doc` ni `_mget` dans les sources lues, et il cherche un
identifiant par `match` sur `UID`, sans ce dictionnaire. Le relevé local du plan ne montre pas non plus ce
chargement. D'autres clients restent possibles (`unverified`).

---

## 2. Recherche tolérante aux fautes

### 2.1 La tolérance aux fautes n'est pas la cause

Les lignes 829, 831, 832, 836 et 841 ont la même requête. Seul le champ agrégé change :

| Ligne | Champ agrégé | Surch | Elasticsearch |
|---|---|---|---|
| 829 | `SEXE` | 1 136 ms | 1 744 ms |
| 831 | `DEPARTEMENT_NAISSANCE` | 1 219 ms | 2 064 ms |
| 841 | `PRENOM.raw` | 1 344 ms | 2 365 ms |
| 832 | `DATE_DECES_NORM` (par date) | 1 832 ms | 3 153 ms |
| **836** | **`AGE_DECES`** | **> 60 000 ms (504)** | 2 111 ms |

Surch devance Elasticsearch sur toute la famille, sauf quand il agrège l'âge.

### 2.2 Chaîne de cause de la ligne 836

1. **L'âge est écrit en nombre à virgule.** Dataprep le calcule par une différence de dates
   (`deces_dataprep.yml:99-101`). La version de pandas épinglée (1.5.3) rend alors un flottant
   (`pandas/core/dtypes/astype.py:336-341`). Le document envoyé contient `87.0`. Établi par les sources, non
   relu dans l'index. Un âge inconnu est retiré du document avant l'envoi (`recipes.py:772-787`).
2. **Surch refuse l'agrégation rapide.** Un nombre à virgule est classé « autre »
   (`state_doc_values.rs:277-289`). Un seul suffit à déclasser le champ pour tout l'index
   (`state_doc_values.rs:108-118`), et l'agrégation rapide s'abandonne (`search_doc_values_aggs.rs:399`,
   `552-553`). Comportement présent depuis `af186019` (15/11/2026) et figé par un test
   (`search_l1c_tests.rs:692-734`, valeur `8.5` ligne 707). Elasticsearch, lui, tronque les flottants sur un
   champ entier.
3. **Surch relit alors chaque document.** `run_streaming_terms_aggs` (`search.rs:5047`) parcourt l'index par
   blocs de 256 (`search.rs:4700`, `5256-5258`). Chaque document est lu, décompressé, copié (`state.rs:1261`)
   puis analysé en JSON complet (`state.rs:2015`, appel `6506`).
4. **Le calcul de note est refait à chaque bloc**, soit 114 677 fois. `streaming_block_scores`
   (`search.rs:4906`, `4916`) recrée tout le contexte : expansion tolérante (`search.rs:11873`), puis
   ouverture des listes (`search.rs:11901`). Pour un segment en repli, la liste entière est décodée dans deux
   vecteurs (`document_index.rs:4674-4681`), puis libérée à la fin du bloc.
5. **La limite de 60 s s'applique.** Il s'agit de la durée d'exécution (`search_executor.rs:44-45`, 504 par
   `error.rs:33-35`), pas de l'attente en file. Le rejeu isolé n'avait pas de file.

Ces notes ne servent à rien ici : la requête demande `size: 0` et `min_score: 0`. Le chemin rapide le sait
déjà et les évite (`search_doc_values_aggs.rs:529-533`).

### 2.3 Lien avec le profil processeur

Le binaire n'a pas de symboles : la répartition entre ces sites est une **hypothèse**, les sites sont prouvés
par le code.

| Relevé pendant le rejeu | Site le plus probable |
|---|---|
| Fautes de page anonyme ≈ 27 % | Deux vecteurs par segment en repli, à chaque bloc (`document_index.rs:4677-4681`). Ordre de grandeur : ≈ 59 Mo par bloc si `PAYS_DECES` est en repli dans les 46 segments (calcul et hypothèse). |
| `__madvise` 7,5 % | Libération immédiate de ces vecteurs : `dirty_decay_ms:0` (`Dockerfile:145`), effectif depuis `5797ff3e` seulement. |
| `__memmove` 29 % | Copies des documents (`state.rs:1261`) et recopie des listes décodées. |
| ≈ 1 processeur, 0 lecture disque | Parcours sur un seul fil (`state.rs:6472-6526`), données déjà en cache. |

### 2.4 Correctif : convertir les entiers dans l'analyseur du champ

Elasticsearch convertit toute valeur d'un champ `byte`, `short`, `integer` ou `long` en entier avant de
l'indexer. Surch doit faire de même. Le document rendu (`_source`) ne change pas.

**Le point de conversion est `FieldMapping::index_analyzer` (`mapping.rs:414-430`).** L'index, le miroir
`_source`, le type de valeur et les requêtes passent déjà par lui. La première version visait `state.rs:7909`.
C'était le mauvais endroit : il alimente aussi les sous-champs, auxquels Elasticsearch donne le texte
d'origine (`87.0`).

Pour ces quatre types, `index_analyzer` rend une nouvelle variante, `ResolvedAnalyzer::Integer(FieldType)`.
Elle s'appuie sur une fonction `coerce_integer(type, texte)`, qui répond : valeur, absente ou refusée.

**Les sites**

| Site | Rôle | Changement |
|---|---|---|
| `mapping.rs:428` et `1143-1225` | Termes indexés, sous-champs entiers | Variante `Integer` : un terme par valeur, aucun si absente. `postings_hold_every_value` vrai. |
| `search.rs:17033-17184`, dont `17082` | Miroir `_source` : vérification des candidats de `_search`, `range` et `multi_match` de `_count` | Aucun : les textes lus ligne 17082 passent ensuite par l'analyseur (lignes 17160 et 17180). |
| **`count.rs:479-517`** | `_count` : `terms` toujours, et `bool.must` dès qu'une clause n'est pas `term` (`count.rs:208-211`, `226-230`) | Sur un champ entier, comparer `query_token` aux termes de `field_tokens_for_source`, comme `search.rs:16614-16630`. Sinon, la ligne 505 repart du texte brut et la ligne 510 ignore les tableaux : `87` cherché sur `87.0` donnerait 1 dans `_search` et 0 dans `_count`. Autres types inchangés. |
| `state_doc_values.rs:244-300` | Type de valeur du champ | Branche entière en premier : valeur jusqu'à 2⁵³ → « entier », absente → aucun, refusée ou tableau → « autre ». Rend aussi le nombre de refus. |
| `state_doc_values.rs:144`, `191` | `KindTracker`, `OwnedKindTracker` | Tuples inchangés : leur analyseur (lignes 160 et 206) porte le type. |
| `mapping.rs:1293-1310` | Requêtes `match`, `term`, `terms` | Fonction propre aux requêtes, appelée avant l'analyseur d'index, qui tronquerait `8.5` en `8`. Résultats : « Côté requête », plus bas. |
| `state.rs:7854-7861` | `accepted_term_token` | Rendre `None` quand cette fonction ne donne aucun terme, jamais une chaîne vide. |
| `search.rs:16218-16252` | `parse_query_text`, `parse_scalar_query_text` | Aucun : ces fonctions ne connaissent pas le champ. La conversion a lieu dans `mapping.rs:1293-1310`. |
| `search.rs:5693-5718` | Vue commune à `terms`, `cardinality`, `composite`, `date_histogram` et à la valeur de tri rendue | Convertir chaque élément, scalaire ou tableau, selon le type du champ. |
| `search.rs:8052`, `17612-17613` | Comparateurs de tri | Même conversion avant de comparer. Leur transmettre le type du champ. |
| `search.rs:13795-13801`, `17794-17802`, `18035-18038` | `missing` du tri | Convertir une fois, quand le champ est connu : `87.0` → `87`. |
| `search.rs:11591-11608`, `11667-11674` | `field_value_factor` | Lire la valeur convertie. Le mapping est disponible chez l'appelant (`search.rs:11507`). |
| `search.rs:16775-16779` | `exists_field_matches`, commune à `_search` et `_count` : `exists` sur un tableau | Sur un champ entier, un élément `""` ne compte plus. |

Trois autres lecteurs directs de `_source` ont été vérifiés et ne changent pas : `search.rs:9048`, sur un
chemin réservé aux champs `keyword` (`search.rs:8834-8836`) ; `search.rs:11678`, qui ne sert qu'aux dates de
`gauss` ; `prefix` et `wildcard` (`search.rs:16669-16712`), qui lisent le texte d'origine de la même façon dans
`_search` et dans `_count`. Elasticsearch refuse ces deux requêtes sur un nombre
(`MappedFieldType.java:269-272`, `286-293`).

**La règle**

Le contrôle de plage porte sur la **partie entière**, après troncature vers 0. Jusqu'à 2⁵³, surch donne ainsi
la même valeur qu'Elasticsearch pour tout nombre que celui-ci accepte.

L'ordre des tests compte. Une chaîne de longueur nulle est absente. Ensuite seulement, les espaces autour du
texte sont retirés : s'il ne reste rien, la valeur est refusée.

| Type | Plage |
|---|---|
| `byte` | −128 à 127 |
| `short` | −32 768 à 32 767 |
| `integer` | −2 147 483 648 à 2 147 483 647 |
| `long` | −2⁶³ à 2⁶³ − 1 |

| Valeur reçue | Résultat dans surch | Elasticsearch 8.6.1 |
|---|---|---|
| Entier sans virgule ni exposant (« entier nu »), nombre ou chaîne (`87`, `-3`, `"87"`, `"007"`) | même entier, en écriture canonique (`"007"` → `7`) | identique |
| Entier nu hors plage de `byte`, `short` ou `long` (`40000` en `short`) | **refusée**, comme `40000.0` | document rejeté |
| Entier nu hors plage d'`integer` (`3000000000`), s'il tient sur 64 bits signés | gardé tel quel ; `3000000000.0` est refusée | document rejeté |
| Valeur à virgule ou à exposant (`87.0`, `8.5`, `-8.5`, `-0.5`, `1e2`), nombre ou chaîne | partie entière : `87`, `8`, `-8`, `0`, `100` | identique |
| Bord de plage (`127.5` en `byte`, `32767.5` en `short`, `2147483647.5` en `integer`) | `127`, `32767`, `2147483647` | identique pour `byte` et `short`. Rejet pour `integer`, et pour la chaîne `"32767.5"` en `short`. |
| `""` (longueur nulle), `null` | champ absent | identique |
| `"   "` (espaces seuls) | **refusée** | document rejeté |
| Partie entière hors plage (`1e30`, `40000.5` en `short`) | **refusée** | document rejeté |
| `Infinity`, booléen, objet, autre texte | **refusée** | document rejeté |
| `"NaN"` | **refusée** | `0` pour `byte`, `short` et `integer` (conversion Java), rejet pour `long` |
| Tableau | chaque élément suit la règle, le champ reste servi par le chemin général | identique |

**Cas limites**

| Valeur reçue | Résultat dans surch |
|---|---|
| `-0`, `-0.0`, `"-0"`, `"-0.0"` | `0`, jamais `-0` |
| `"+87"` | `87`, accepté comme en Java |
| Entier de 2⁶³ ou plus, comme `9223372036854775808` | refusée pour les quatre types : il ne tient pas sur 64 bits signés |
| `"-9223372036854775808.9"` en `long` | `-9223372036854775808`, calculé sur le texte, sans `f64` |
| `1e-1000000` | `0`, pour les quatre types |
| `"1e1000000"` | refusée, sans allouer un million de chiffres |

Précisions pour le code :

- **Refusée** veut dire : le texte est indexé tel quel, comme aujourd'hui, le champ quitte le chemin rapide, et
  un nouveau compteur augmente. L'effet sur chaque lecteur est fixé plus bas.
- **Calcul.** Lire d'abord le texte comme un entier signé sur 64 bits. S'il se lit, contrôler la plage du type,
  sauf pour `integer`. Sinon, pour `byte`, `short` et `integer`, passer par `f64` comme Elasticsearch : refuser
  `NaN` et les infinis, tronquer, contrôler la plage. Pour `long`, tronquer le texte décimal : au-delà de 19
  chiffres entiers significatifs, refuser sans allouer ; un exposant très négatif donne `0`.
- **Jamais de saturation.** En Rust, `f64 as i64` borne en silence : le contrôle de plage passe avant la
  conversion.
- **Plage des entiers nus : contrôlée pour `byte` et `short`, pas pour `integer`.** Le mapping dynamique donne
  `integer` à tout entier (`mapping.rs:1861-1884`), là où Elasticsearch choisit `long` : contrôler casserait
  des champs qui marchent, comme une date en millisecondes. Il ne donne jamais `byte` ni `short`, donc rien n'y
  justifie d'exemption. Pour `long`, tout entier signé sur 64 bits est dans la plage.
- **Au-delà de 2⁵³**, une valeur à virgule peut différer d'Elasticsearch de quelques unités, ou être refusée
  au bord exact de la plage de `long`. Ces champs sont déjà hors du chemin rapide (`state_doc_values.rs:32`).

**Valeur absente, valeur refusée**

**Décision : `"   "` est refusée, pas absente.** Elasticsearch ne tient pour absente qu'une chaîne de longueur
nulle (`NumberFieldMapper.java:1741`) ; des espaces seuls partent à la conversion, qui échoue, et le document
est rejeté. `exists` reste donc vrai sur `"   "`, comme aujourd'hui (`search.rs:16774`).

| Lecteur | Absente (`""`, `null`) | Refusée (`"   "`, `1e30`, `"NaN"`, `"abc"`) |
|---|---|---|
| Index, miroir `_source` | aucun terme | le texte tel quel |
| Type de valeur | aucun, chemin rapide conservé | « autre », chemin général |
| Agrégations, par `value_from` | `None`. Dans un tableau, l'élément est retiré ; `None` s'il ne reste rien. | valeur d'origine : un groupe à son nom |
| Tri : `sort_key_for_clause`, `compare_sort_clause` et valeur rendue (`search.rs:17968-17982`) | `None`, donc `missing` | `None`, donc `missing`. Dans un tableau, l'élément est retiré. |
| `field_value_factor` | `None`, donc `missing` | `None`, donc `missing` : jamais le flottant brut, ni `NaN`, ni l'infini |
| `exists` | faux, `[""]` compris | vrai |

- `drop_ignored_values` (`search.rs:5759-5777`) donne le modèle : elle retire des éléments et rend `None` si
  rien ne reste. `document_keys_from` (`search.rs:5803-5837`) ne change pas : il reçoit une valeur déjà
  filtrée. Sans cela, `""` créerait un groupe vide par le chemin général et aucun par le chemin rapide.
- Les trois lecteurs du tri appellent la même fonction. L'ordre et la clé affichée ne peuvent donc plus se
  contredire. Un nombre n'est plus comparé à un texte, mélange qui fait aujourd'hui abandonner le tri rapide
  (`search.rs:8456-8465`).
- `field_value_factor` rend toujours `missing` pour un tableau. Elasticsearch prend la plus petite valeur
  (`FieldValueFactorFunction.java:69-70`) : écart existant, documenté.

**Côté requête**

`term`, `terms`, `match` et `multi_match` passent par la même fonction, dans `_search` comme dans `_count`.
Seul `match` manque à `_count`, qui le refuse déjà aujourd'hui (`count.rs:324-364`).

| Valeur cherchée | Terme lu dans l'index | Résultat |
|---|---|---|
| `87`, `87.0`, `"87.0"`, `" 87 "`, `"+87"` | `87` | les documents à 87 |
| `"007"` | `7` | les documents à 7 |
| `"1e2"` | `100` | les documents à 100 |
| `-0.0` | `0` | les documents à 0 |
| `8.5` | `8.5`, laissé tel quel | 0 document : dans la plage, aucun terme indexé n'a de partie décimale |
| `"   "` | aucun | 0 document |
| Hors plage : `1e30`, `40000` ou `40000.0` en `short`, `3000000000.0` en `integer` | aucun | 0 document |
| `3000000000` en `integer` | `3000000000` | les documents à 3000000000 : même exemption qu'à l'index |
| Autre texte, comme `"abc"` | `abc`, laissé tel quel | les seuls documents dont la valeur refusée a ce texte, comme aujourd'hui |

« Aucun terme » veut dire une liste vide pour `match`, et `None` pour `accepted_term_token` (`state.rs:7854`).
Une chaîne vide serait ambiguë : elle désigne déjà la valeur vide des champs `keyword`.

**Compteur de refus : `surch_integer_values_refused_total`, par index et par champ**

- **Un seul site l'augmente, à l'écriture** : la boucle finale d'`insert` (`state_index_writer.rs:1982-1986`),
  qui range déjà les types de valeurs du lot. Elle ne voit que les documents réellement écrits : ni conflit, ni
  écriture sans effet, ni erreur de stockage (`state_index_writer.rs:1834-1842`).
- `classify_field_value` rend le nombre de refus à côté du type de valeur. `PreparedWrite` et `SequencedChunk`
  transportent les deux ensemble. `OwnedKindTracker` connaît le nom du champ. Celui de l'index descend de
  `write_chunk` (`state_index_writer.rs:2261-2263`, appel ligne 2323).
- **N'augmentent jamais le compteur** : `mapping.rs`, qui ne connaît ni l'index ni le champ et sert aussi aux
  lectures ; la recherche ; `rebuild_index` (`state.rs:4636`) et la migration (`state.rs:4761`), qui relisent
  des valeurs déjà comptées.
- **Tableau** : chaque élément est contrôlé, tableaux imbriqués compris, comme l'index les lit
  (`state.rs:7906-7921`). Chaque élément refusé compte pour un, un élément absent ne compte pas. Le champ passe
  « autre » même sans refus : un compteur à 0 ne garantit donc pas le chemin rapide.
- Un document remplacé dans le même envoi compte, comme pour les types de valeurs
  (`state_index_writer.rs:1906`).
- La série est écrite dès le premier envoi, même à 0. Elle ne survit pas à un redémarrage : la garde du §4.4 la
  lit donc avant. Cette garde refuse aussi une série absente, pour ne pas laisser passer une image sans ce
  compteur.

**Écarts restants, documentés**

- Surch ne rejette pas un document mal formé (lot séparé, `state.rs:7675-7694`).
- Une requête `term` hors plage rend 0 document. Elasticsearch fait de même en `byte` et `short` tant que la
  valeur tient dans `integer` (`NumberFieldMapper.java:735-737`, `824-826`), et répond 400 au-delà.
- `" 87 "` en `long` est rejeté par Elasticsearch, qui n'y retire pas les espaces
  (`AbstractXContentParser.java:163-190`). Surch l'accepte.
- Les écritures propres à Java, comme `87d`, sont refusées.
- **Sous-champ entier agrégé** : sa clé reste un texte, `"87"`, sur les deux chemins (`mapping.rs:1360-1367`,
  `search.rs:5816-5823`). Elasticsearch rend un nombre. `AGE_DECES` est de premier niveau, donc non concerné.
  T2a n'agrège aucun sous-champ entier.

Sources : `AbstractXContentParser.java:109-207`, `NumberFieldMapper.java:701-732`, `794-821`, `913-938`,
`1246-1261`, `1736-1748`, `JsonParser.java:1707-1716`, `ParserBase.java:972-1036`,
`IndexFieldData.java:165-189`, `FieldValueFactorFunction.java:66-79`.

### 2.5 Compatibilité des index existants

**Pourquoi il faut une version.** Un index écrit par `d45c0f5` contient le terme `87.0`. Le nouveau binaire y
chercherait `87`, et son miroir `_source` produirait aussi `87`. `_search` et `_count` se contrediraient sans
erreur visible.

**Décision : `SEGMENT_FORMAT_VERSION` passe de 2 à 3** (`document_index/persist.rs:55`). La version 3 garantit
deux choses : les termes entiers sont convertis, et le compteur de morts du §3.5 est présent. Une seule
reconstruction suffit donc pour les deux P0 de données.

| Index à ouvrir | Comportement du nouveau binaire |
|---|---|
| Au moins un segment v1 | Migration actuelle, quelle que soit la taille. Elle convertit aussi les entiers. Cette ligne passe avant les suivantes. |
| Tous les segments en v3 | Ouverture normale. |
| Au moins un segment v2, et tous les champs entiers garantis | Ouverture normale : la conversion n'y changerait rien. **Le premier commit réécrit ces segments en v3.** |
| Au moins un segment v2, champ entier non garanti, au plus 1 000 000 de documents | Migration existante depuis `_source`, validée avant de servir (`state.rs:12199-12219`). |
| Même cas, plus de 1 000 000 de documents | **Refus d'ouvrir**, avec un message qui nomme le champ et demande de reconstruire l'index. |

- « Garanti » se lit dans les types de valeurs enregistrés (`state.rs:12078-12094`,
  `state_doc_values.rs:108-118`) : le champ doit être « entier » ou « sans valeur ». Un sous-champ entier n'y
  figure pas, et des types inconnus (`state.rs:12087-12093`) n'en disent rien : le champ est alors non garanti.
- « Entier » ne dit rien de la plage, que `d45c0f5` ne contrôle pas. Pour `byte` et `short`, l'ouverture relit
  donc aussi les termes du champ dans le dictionnaire de chaque segment v2. Un terme hors plage, comme `40000`
  en `short`, rend le champ non garanti.
- Le refus se place dès la lecture des types de valeurs (`state.rs:12094`), avant la table des identifiants
  (`state.rs:12114`) et avant le ménage des fichiers (`state.rs:12160`). Le processus s'arrête donc avec un
  message, pas par manque de mémoire, et le répertoire reste intact.
- Un champ `long` aux valeurs supérieures à 2⁵³ est aussi classé « autre » : au-dessus du seuil, un tel index
  serait refusé sans nécessité. Le mapping matchID n'a pas ce cas : ses deux champs entiers sont `AGE_DECES`
  et `SOURCE_LINE`.
- Le seuil est une proposition à mesurer. La migration garde tout l'index dans un seul bloc en mémoire
  (`state.rs:4728`). À 28,9 M documents, une reconstruction voisine dépasse déjà 4608 Mio
  (`plan/mvp-matchid.md:674-676`).

**Pas d'index mêlant v2 et v3**

Le cache d'écriture reprend les `.seg` intacts (`document_index/persist.rs:632-643`). Sans précaution, un index
v2 accepté garderait donc ses segments v2 après un commit. Il suffirait alors d'écrire `[87.0, 88.0]` ou une
valeur refusée, ou d'ajouter un sous-champ entier, pour que le champ perde sa garantie. À l'ouverture suivante,
le binaire refuserait son propre commit.

**Décision : le premier commit après l'ouverture réécrit en v3 chaque `.seg` v2.**

- `decode_segment` rend la version lue (`document_index/persist.rs:358-376`), et chaque entrée de
  `SegmentPersistCache` la garde (`document_index/persist.rs:127-131`).
- Une entrée antérieure à la v3 n'est jamais « inchangée » (ligne 633), ni reprise telle quelle (lignes
  642-644). Ses fichiers `.pst` et `.sub` sont gardés (lignes 645-650). Seul le `.seg` est réécrit, une fois,
  depuis la mémoire.
- Le premier `_refresh` suffit, même sans écriture : il écrit toujours un manifeste (`state_commit.rs:621-631`).
- Le résultat est exact. L'ouverture n'a accepté que des segments v2 dont les termes sont déjà ceux de la v3 :
  une garantie perdue plus tard n'a plus d'effet.
- Un arrêt avant le manifeste laisse la génération v2 intacte.

**Deux indicateurs au lieu d'un.** `has_legacy_segments` (`document_index.rs:497`, lu par `state.rs:12199`) ne
désigne que la v1. Il devient `has_v1_segments` et garde son rôle : migrer le terme vide des champs `keyword`,
même sans champ entier. Le nouveau `has_v2_segments` ne sert qu'au contrôle des champs entiers à l'ouverture.
`clear` remet les deux à faux (`document_index.rs:3198`).

**Conséquences pour la sauvegarde du 31/12.** Son champ `AGE_DECES` est classé « autre » et elle compte
29,36 M documents : le nouveau binaire la refuse. Seule l'image `d45c0f5` l'ouvre
(`ghcr.io/rhanka/surch@sha256:7c017cb295627eb9e93983cb42e69003a8afe1c7924fb801883ca2058be9a8f4`). **L'étape A
se joue avec cette image et aucune autre.**

**Retour arrière.** `d45c0f5` refuse un index v3 (`VersionMismatch`). Garder l'image et la sauvegarde du 31/12
jusqu'à la fin de la campagne. Un index v2 accepté passe lui aussi en v3 dès le premier `_refresh` : essayer le
nouveau binaire sur une copie.

### 2.6 Second correctif : ne plus refaire le calcul de note à chaque bloc

Il sert aux champs qui restent sur le chemin général, comme les tableaux. **Il ne suffit pas pour la ligne
836** : lire et analyser 29 M documents resterait trop long. À traiter après l'étape B.

1. **Pas de calcul de note quand il ne sert pas** : `size` vaut 0, `min_score` est absent, nul ou négatif, et
   `scoring_needs_source` est faux. C'est la condition du chemin rapide (`search_doc_values_aggs.rs:525-533`).
2. **`max_score` reste `null`** dans ce cas (`search.rs:4856-4862`). Le document représentant d'un groupe est
   choisi par note (`search.rs:4874-4880`), ce qui n'affecte que l'affichage de la clé. Une fois les clés
   converties, elle est la même pour tous.
3. **Sinon, un seul contexte pour tout le parcours**, avec remise à zéro explicite de `disk_batch`,
   `group_batch`, `batch_ids` et `batch_slot` à chaque bloc. Aujourd'hui, un contexte neuf garantit cette
   remise à zéro (`search.rs:4898-4905`). `prepare_batch` ne la fait pas quand il sort tôt
   (`search.rs:12013-12050`).

### 2.7 Temps au 95e centile

**Aucune cible n'est promise avant mesure.** Le correctif lève deux verrous prouvés, mais il ajoute aussi un
coût.

| Relevé du 31/12, limites A, 95e centile | Surch | Elasticsearch | Rapport |
|---|---|---|---|
| Forme unitaire | 304 ms | 117 ms | 2,60 |
| Lots de 20 | 758 ms | 249 ms | 3,04 |
| Lots de 50 | 1 871 ms | 738 ms | 2,54 |
| Mixte | 1 328 ms | 491 ms | 2,70 |
| Recherches isolées, hors 836 | 168 ms | 113 ms | 1,49 |

Les quatre premières lignes portent sur les 920 requêtes, comptages et `_cat` compris. La dernière ne porte
que sur les recherches : leur médiane y est de 51 ms contre 15 ms.

| Facteur | Effet | Évolution avec ce dossier |
|---|---|---|
| Un champ en repli | Coupe les lectures par sauts pour *tout* l'index (`document_index.rs:3622`) | Levé par l'étape B |
| Documents morts | `has_tombstones` ferme la lecture rapide d'un terme seul (`state.rs:11007`) et filtre chaque lecture. Aujourd'hui, ce verrou reste fermé même après purge. | Levé par le §3.5, après purge |
| 93 segments | Chaque terme est cherché 93 fois | Levé par la fusion complète |
| `SURCH_IDMAP_DISK=1` | **+30 à +60 ms sur la médiane**, sous charge, relevé local du plan (`plan/mvp-matchid.md:663-673`) | **Ajouté par l'étape B** |
| `dirty_decay_ms:0` | Rend la mémoire aussitôt, puis la redemande | Inchangé, à essayer séparément |

La lecture rapide d'un terme seul demande les deux premières conditions à la fois : aucun champ en repli,
aucun mort dans les listes. Le plafond seul ne la rouvre pas. La part de chaque facteur est une **hypothèse**.

**Mesure à faire sur VM b3-32**, sur le même index v3 fusionné, avec les 920 requêtes, en isolé puis en
séries, trois passes alternées :

| Essai | Réglages | Question |
|---|---|---|
| 1 | Les deux réglages actifs | Le correctif suffit-il ? |
| 2 | `SURCH_PREFIX_DISK=1` seul | Combien coûte la lecture des identifiants sur disque ? |
| 3 | Essai 1 avec `dirty_decay_ms:1000` | Combien coûte la restitution immédiate ? |

Si l'essai 2 est nettement meilleur, laisser les identifiants en RAM reste possible : +1,32 Go, soit ≈ 2,8 Go
à l'ouverture (calcul), toujours sous 4608 Mio. Si aucun essai n'approche Elasticsearch, l'écart restant
relève d'un autre lot, à diagnostiquer avec un binaire qui garde ses symboles.

**Ligne 836.** ≈ 1,2 s attendues, par analogie avec 829, 831 et 841 (**hypothèse**, cible ≤ 2,4 s). Une
condition : **aucune valeur refusée dans `AGE_DECES`**, car une seule renvoie tout le champ sur le chemin
lent. Les chaînes numériques sont désormais converties. Les sources rendent la forme en chaîne improbable,
mais elle n'est pas exclue sur le corpus réel : aucun document n'a été relu. L'étape A permet ce contrôle
(§5.1).

### 2.8 Pourquoi le 29/12 ne l'a pas montré

Le générateur de corpus du 29/12 écrit des âges entiers et n'écrit pas `PAYS_DECES`. La famille 829-841 ne
trouvait donc aucun document. Les temps des deux jours ne mesurent pas le même travail.

### 2.9 Effets voisins (déduits du code, absents des 920 requêtes)

- Recherche par âge exact : l'index contient `87.0`, la requête cherche `87`, donc 0 résultat. Dataprep et
  deces-backend peuvent produire ce cas (`deces-backend/src/queries.ts:208-223`).
- Tri par âge : la valeur de tri rendue passe pour manquante (`search.rs:18066`).
- Les recherches par tranche d'âge ne sont pas touchées.

Le même correctif règle les deux premiers.

---

## 3. Écarts de notes

### 3.1 Ce qui diffère

Sur les 409 recherches comparées, 290 sont conformes. Parmi elles, 279 n'ont **aucune note calculée** : 256
sont triées sans requête, 23 demandent `size: 0`. Les 11 autres tiennent en une page, et le diagnostic ne dit
pas si elles ont des résultats (`unverified`). Les 119 restantes (84 + 35) ont toutes des notes différentes. À
ces 11 près, l'écart touche donc **toute recherche notée**, pas une forme particulière.

Source : tableau du §4 du diagnostic, croisé avec la structure des 920 requêtes rejouées
(`rejeu920/queries.ndjson`, dépôt matchID). Ce décompte a été refait pour la révision, sans lire aucune
valeur.

**Au moins 37 des 38 recherches par identifiant diffèrent.** Ce n'est pas un relevé direct mais une déduction.
Le diagnostic compte 304 recherches simples, dont 257 conformes. Parmi elles, 256 n'ont pas de requête et sont
conformes par construction. Il en reste donc une seule parmi les 48 autres : 38 par identifiant, 10 en plein
texte. Le champ `UID` n'a pas de longueur de document et sa valeur est presque toujours unique. Un écart aussi
systématique ne peut venir que du **nombre total de documents**.

### 3.2 Cause

Les 159 812 lignes en double de la source reçoivent le même identifiant (empreinte de la ligne,
`deces_dataprep.yml:14-15`). Elles réécrivent un document existant. L'ancienne version reste comptée jusqu'à
ce qu'une fusion l'efface :

- nombre de documents et longueur moyenne : `document_index.rs:3894-3895`, somme par segment, morts compris ;
- fréquence d'un terme : `document_index.rs:4664-4690`, avant retrait des morts (commentaire ligne 775) ;
- après purge seulement, « scores only depend on the live documents » : `state_merge_lane.rs:658-660`.

Lucene fait de même (`l7-score-parity-gate.md:127-128`). Chaque moteur fusionne à son rythme, donc chacun
compte un nombre différent de morts. **Hypothèse** sur les quantités : elles n'ont pas été relevées. Surch
affiche d'ailleurs toujours `docs.deleted = 0`, valeur écrite en dur (`cat.rs:388`).

### 3.3 Les ordres de grandeur concordent (calcul)

| Écart d'entrée | Effet sur la note |
|---|---|
| Nombre de documents + 0,54 % | 0,03 % sur une recherche par identifiant |
| Fréquence d'un nom rare, 20 → 21 | 0,34 % (maximum mesuré : 0,31 %) |

### 3.4 Causes écartées

| Piste | Pourquoi |
|---|---|
| Statistiques par segment | Surch additionne tous les segments (`document_index.rs:3884-3909`). Elasticsearch a un seul shard, et le test `dfs` n'a rien changé. |
| Longueurs arrondies sur un octet | Même codage que Lucene (`document_index.rs:2156-2166`) ; la longueur moyenne utilise le total exact (`document_index.rs:3895`). |
| Paramètres BM25, arrondis | Valeurs de Lucene, 1,2 et 0,75 (`crates/surch-search/src/scoring.rs:137`). Le 29/12, sans réécriture, 27 comparaisons sur 27 identiques au bit près. |
| Valeurs vides des champs `.raw` | **Erreur de la première version.** Surch les compte comme Lucene depuis le 30/11/2026 (`4965ae12`, `document_index.rs:4878-4880`, `6240`, `6277`), avec un test au bit près (`crates/surch-api/tests/l7_es_explain_parity.rs:225-241`). La page qui disait le contraire est périmée (§5.2). |

### 3.5 Correctif, partie 1 : compter les morts non purgés

**Le problème.** Une fusion purge les listes mais ne renumérote pas les documents. Un segment purgé garde donc
des numéros sans document. Rien ne distingue aujourd'hui « mort encore compté dans les notes » de « trou déjà
purgé ». C'est pourquoi `docs.deleted` ne pourrait jamais revenir à 0.

**Le compteur.** Ajouter `unpurged_dead: u32` à `Segment` (`document_index.rs:1201-1243`), enregistré en v3 :
nombre de documents morts dont les listes et les statistiques portent encore la trace.

**Règle unique : il n'augmente que si `live_docs.remove(…)` rend vrai** (`document_index.rs:140-153`). Un même
mort peut être présenté deux fois. Il ne compte qu'une fois.

| Moment | Effet sur le compteur | Code |
|---|---|---|
| Scellement | + bits réellement effacés par la boucle. **Pas** `doc_count − vivants` : un document remplacé dans le même envoi n'a aucune entrée dans les listes. | `document_index/generation.rs:426-430` |
| Mort mise en attente : **chemin de production** (`state.rs:4862`) | Aucun : cette mort est comptée par l'attente. Le second indicateur passe à vrai (plus bas). | `document_index/generation.rs:592-622` ; `document_index.rs:3442-3446` |
| Mort appliquée au segment | + bits effacés, au repli de l'attente comme sur le segment actif | `document_index.rs:3330-3334`, `3419-3434` |
| Fusion | Le segment produit part de 0 | `document_index/merge_lane.rs:133-144` |
| Morts survenues pendant la fusion | + bits effacés, dans les **deux** boucles de `carry_deaths`. Un mort déjà en attente au plan est déjà purgé ; si un commit le replie pendant la fusion, la seconde boucle le présente à nouveau. | `document_index/merge_lane.rs:154-168` |
| Écriture | On écrit compteur + (`segment.live_docs.count()` − `live_docs.count()`), jamais le nombre brut de morts en attente. | `document_index/persist.rs:628-657`, `682-694` |
| Lecture d'un segment v1 ou v2 | Portée du segment − vivants, valeur prudente (plus bas) | `document_index/persist.rs:854-889` |
| `clear` | Remis à 0, y compris quand le segment unique est réutilisé | `document_index.rs:3192`, `3206-3227` |

**Segments v1 et v2**

Un très ancien index d'un seul segment a `doc_count = 0` malgré ses documents. `doc_count − vivants` y
déborderait, ou donnerait 0 : le filtre des listes se fermerait, et les morts reviendraient dans les
recherches. `decode_segment` ne connaît pas la fin d'un tel segment. Le calcul se fait donc à l'ouverture, dans
`open_persisted_with` :

1. Décoder tous les segments et contrôler leur ordre.
2. Calculer la portée de chacun comme `recompute_has_tombstones` (`document_index.rs:3458-3467`) : `doc_count`,
   ou, s'il vaut 0, la distance jusqu'au segment suivant, `next_doc_id_hint` pour le dernier.
3. Poser `unpurged_dead = portée.saturating_sub(vivants)`. Exemple : 950 vivants pour `next_doc_id_hint = 1000`
   donnent 50.
4. Ensuite seulement, créer les `Arc` et le cache (`document_index/persist.rs:860-873`). Le cache reconnaît un
   segment à son adresse, qu'une modification faite après coup changerait.

Cette valeur compte aussi les trous déjà purgés. `docs.deleted` peut donc être trop haut jusqu'à la purge
suivante, jamais trop bas.

**Le champ n'existe qu'en v3.** `encode_segment` (`document_index/persist.rs:294-341`) reçoit la version et
n'écrit `unpurged_dead` qu'en v3. La fixture v1 passe par la même fonction
(`document_index/persist.rs:540-546`) : quatre octets de trop feraient échouer sa relecture. En v3, l'ouverture
contrôle `unpurged_dead ≤ portée − vivants` ; sinon elle rend `PersistError::corrupt` et nomme le `.seg`.

**Ses trois usages**

1. `docs.deleted` (`cat.rs:388`) : somme des compteurs, plus les morts en attente. Rien n'est compté deux fois,
   car une mort n'entre en attente que si son bit est encore vivant (`document_index/generation.rs:607`,
   `document_index.rs:3436`). La valeur revient à 0 après purge.
2. `plan_expunge` et `purged` (`document_index/merge_lane.rs:268-280`, `106-109`) testent le compteur et
   l'attente. Un second appel ne réécrit rien.
3. Un second indicateur, `has_unpurged_dead`, dit que les listes contiennent des morts. Il retombe après purge
   et rouvre les lectures rapides.

**Pourquoi deux indicateurs.** Les fusions ne purgent ni les listes de préfixes
(`document_index/prefix_layers.rs:70-82`) ni les colonnes (`document_index.rs:5799-5828`). Leur filtre doit
rester actif après purge, sinon des morts réapparaissent.

| Indicateur | Vrai tant que | Lecteurs |
|---|---|---|
| `has_tombstones`, inchangé | un numéro n'a plus de document vivant | Préfixes et état vivant : `document_index.rs:3356`, `3370`, `4222`, `4277`, `4297`, `4787` |
| `has_unpurged_dead`, listes seules | il reste des morts en attente, ou un compteur non nul | Lecteurs de listes : `document_index.rs:779`, `837-838`, `879`, `3585`, `3669`, `3753`, `3782`, `4611`, `4740` ; assertions `3521`, `3536`, `3554`, `4578` ; `state.rs:7175`, `11007` |

**Où les deux changent.** Aucun autre site ne modifie `has_tombstones`.

| Site | `has_tombstones` | `has_unpurged_dead` |
|---|---|---|
| `tombstone_docs_published` (`document_index/generation.rs:616`) | vrai | **vrai** |
| `tombstone_docs`, segment actif et attente (`document_index.rs:3430`, `3445`) | vrai | **vrai** |
| `install_joined_segment` (`document_index/generation.rs:664-666`) | vrai si `has_dead_docs()`, trous compris | vrai **seulement** si `unpurged_dead > 0` |
| `clear` (`document_index.rs:3192`) | faux | faux |
| `recompute_has_tombstones` (`document_index.rs:3454-3470`) | calcul actuel | calculé en même temps : attente non vide, ou un compteur non nul |

- Oublier les deux premières lignes rendrait des documents réécrits ou supprimés dans les recherches.
- Lier la troisième à `has_dead_docs()` fermerait les lectures rapides pour un simple remplacement dans un
  envoi.
- `recompute_has_tombstones` sert après un repli, une fusion et une ouverture (`document_index.rs:3339`,
  `document_index/merge_lane.rs:318`, `336`, `document_index/persist.rs:889`).
- **La fusion en série n'y arrive pas toujours** (`document_index.rs:2647`,
  `document_index/generation.rs:775`) : `clear_merged_tombstones` sort avant le calcul si aucune mort n'attend
  (`document_index/merge_lane.rs:329-331`). Elle doit recalculer dans tous les cas, sinon le second indicateur
  reste vrai après purge.

Purger aussi les préfixes et les colonnes est hors périmètre : le gain serait de la place disque.

### 3.6 Correctif, partie 2 : contrat de `POST /{index}/_forcemerge`

La route se câble à côté de `_refresh` (`lib.rs:261`) et s'exécute comme elle dans `spawn_blocking`
(`index.rs:227-228`).

| Élément | Comportement |
|---|---|
| Cible | Index ou alias, par `resolve_index` (`state.rs:9464-9477`), sur le modèle de `mapping_handler` (`index.rs:257-277`). `_refresh` n'accepte pas les alias (`index.rs:219-228`) : ne pas le copier. Nom inconnu : 404. |
| `max_num_segments=1` | Publie les écritures en attente, puis fusionne en un seul tous les segments scellés (« Quoi fusionner », plus bas). Sans effet s'il n'y a qu'un segment sans mort. |
| `max_num_segments` supérieur à 1 | 400, message explicite. |
| `max_num_segments` absent, nul ou négatif | Seulement les fusions dues par la politique courante, reprises si un commit les interrompt. |
| `only_expunge_deletes=true` | Réécrit chaque segment qui contient des morts. Elasticsearch ne le fait qu'au-delà de 10 % de morts (`MergePolicyConfig.java:108`) : écart documenté. |
| `only_expunge_deletes=true` avec un `max_num_segments` autre que −1 | 400, avec le message d'Elasticsearch (`ForceMergeRequest.java:180-185`). |
| `only_expunge_deletes=false` avec `max_num_segments=1` | **Accepté** : même effet que `max_num_segments=1` seul. |
| Valeur illisible, comme `max_num_segments=abc` ou `flush=maybe` | 400, comme Elasticsearch (`RestRequest.java:418-428`, `Booleans.java:55-62`). Un booléen sans valeur (`?flush`) vaut vrai (`RestRequest.java:443-451`). |
| `flush`, vrai par défaut | Écrit le manifeste avant de répondre, par `refresh_index` (`state_commit.rs:810-835`, écriture `631`). Sans cette écriture, une sauvegarde prise ensuite garde les anciens segments. |
| `flush=false` | Aucun commit. Les jauges sont tout de même rafraîchies. |
| `wait_for_completion=false`, paramètre inconnu | 400 : surch n'a pas d'API de suivi de tâches. |
| Réponse | `{"_shards":{"total":N,"successful":N,"failed":0}}`, un shard par index visé. |
| Échec | 500, comme `_refresh`. Les index d'un alias sont traités l'un après l'autre : le premier échec arrête tout. Les index déjà fusionnés le restent, et relancer l'appel ne les réécrit pas. Elasticsearch compterait l'échec dans `_shards.failed` : écart documenté, côté Elasticsearch `unverified`. |
| Jauges | `surch_index_segment_count` (`stats.rs:600`), `surch_postings_p2_fallback_fields` (`stats.rs:140`), et une nouvelle : `surch_index_deleted_docs`, plus bas. |

**Quoi fusionner**

`plan_run` est interne et lit `run[0]` sans contrôle (`document_index/merge_lane.rs:197-199`) : une plage vide
la ferait paniquer. Une fonction publique, `plan_forcemerge`, traite donc chaque cas. Elle fusionne de `first` à
`sealed` : `first` vaut `first_mergeable()` (`document_index.rs:2657-2659`), soit 0 sauf pour de très anciens
fichiers, et `sealed` vaut `segments.len() − 1`. Le segment actif, vide après publication, reste exclu
(`document_index/merge_lane.rs:303`).

| Situation avec `max_num_segments=1` | Plan |
|---|---|
| Aucun segment scellé (`sealed <= first`), index vide compris | aucun |
| Un seul segment scellé, avec `unpurged_dead > 0` ou une mort en attente dans sa plage | `plan_run(first, first + 1)` : il est réécrit sans ses morts |
| Un seul segment scellé, sans mort | aucun : relancer l'appel ne réécrit rien |
| Au moins deux segments scellés | `plan_run(first, sealed)` |
| Ancien index d'un seul segment **non scellé** : `doc_count = 0`, mais `next_doc_id_hint > doc_base` | **Décision : le sceller d'abord**, puis appliquer les lignes du dessus |
| Ancienne base sans taille, suivie d'autres segments (`scroll_base`, `document_index/persist.rs:876-879`) | 400 : cette base n'est jamais fusionnée, il faut reconstruire l'index. `only_expunge_deletes=true` purge les autres segments. |

- **Sceller l'ancien index.** Sous le verrou de publication, `seal_trailing_segment_doc_count()` puis
  `push_empty_active_segment(next_doc_id_hint)`, comme `install_generation` (`state.rs:4855-4857`). Sans cela,
  la route répondrait 200 sans rien fusionner. La même étape précède `only_expunge_deletes=true`. Seul un index
  jamais réécrit depuis le lot M2 a cette forme : une reconstruction ou une migration scelle déjà
  (`state.rs:4689-4690`, `4805-4806`).
- **`plan_expunge` part de `first_mergeable()`**, et non de 0 (`document_index/merge_lane.rs:275`). Sinon,
  l'ancienne base sans taille donnerait une plage vide.

**Prendre les deux voies de fusion**

Une petite fusion peut tourner à côté d'une longue, dans une seconde voie (`state_merge_lane.rs:420-463`).
`expunge_deletes`, le modèle à suivre, ne prend que la première (`state_merge_lane.rs:662-685`). Avec elle
seule, `_forcemerge` planifierait par-dessus une petite fusion en cours, écrirait ≈ 10,5 Go, puis serait refusé
à l'installation (`document_index/merge_lane.rs:297-305`). Pour `max_num_segments=1` comme pour
`only_expunge_deletes=true` :

1. Prendre `merges.turn(true)`, puis `small_merges.turn(true)`, toujours dans cet ordre. La petite fusion en
   cours se termine avant.
2. Planifier, inscrire la plage dans la première voie (`state_merge_lane.rs:502`), puis rendre la seconde. La
   garder bloquerait les publications pendant toute la fusion.
3. **Les petites fusions relisent `large_end()` après avoir pris leur tour**, et s'arrêtent s'il n'y a plus de
   longue fusion (`state_merge_lane.rs:427-435`, `449-456`). Elles le lisent aujourd'hui avant : l'une d'elles,
   en attente de son tour, viserait encore une plage que `_forcemerge` vient de prendre.

**Reprises**

| Résultat d'une fusion | Suite |
|---|---|
| `Done` | Terminé. Pour `only_expunge_deletes=true`, segment suivant. |
| `Cancelled`, ou voie tenue par un commit | `wait_released()`, puis nouveau plan. Au plus trois interruptions de suite (`state_merge_lane.rs:34`). |
| `Refused` | Nouveau plan. |
| Erreur | 500. |

- **Le mode par défaut repart aussi.** `run_merges` rend `Ok(())` même quand un commit l'interrompt ou tient la
  voie (`state_merge_lane.rs:351`, `369-371`). Elle doit dire si elle a fini. La route la relance tant que ce
  n'est pas le cas ; les autres appelants ignorent cette réponse.
- `run_merge` seul ne suffit pas : il lance l'écriture des fichiers en tâche de fond, sans manifeste
  (`state_merge_lane.rs:547`).
- La fusion complète dépasse volontairement `SURCH_MERGE_MAX_DOCS=7000000`. La politique ne reprendra jamais
  un tel segment. À réserver à un index qui n'est plus écrit : les documents publiés pendant la fusion restent
  dans des segments à part.

**Jauge `surch_index_deleted_docs`**

Une seule fonction, `DocumentIndex::deleted_docs()`, rend la somme des compteurs et des morts en attente. La
colonne `docs.deleted` (`cat.rs:388`) et la jauge l'appellent toutes deux.

| Étape de la jauge | Code |
|---|---|
| Nouveau champ d'`IndexGaugeSnapshot` | `state.rs:2495-2508` |
| Rempli sous le même verrou que les autres | `state.rs:11709-11722` |
| Transmis à `set_gauges`, qui publie la série | `stats.rs:40-58`, `479-608` |
| Remis à 0 à la suppression de l'index, par `clear_memory_gauges` | `stats.rs:455-471`, appel `state.rs:9332` |

### 3.7 Comparer au bit près : procédure et écarts résiduels

**Un seul segment est exigé des deux côtés**, pour deux raisons. `only_expunge_deletes` ne purgerait rien côté
Elasticsearch : 0,54 % de morts, sous son seuil de 10 %. Et Lucene écarte par segment les clauses optionnelles
sans résultat, ce qui change la note (`l7-score-parity-gate.md:258-262`).

| Étape | Surch | Elasticsearch |
|---|---|---|
| 1 | `_refresh` | `_flush` |
| 2 | — | Attendre au moins 30 s sans écriture |
| 3 | `_forcemerge?max_num_segments=1` | `_forcemerge?max_num_segments=1` |
| 4 | Vérifier : 1 segment, `docs.deleted = 0` | Vérifier : 1 segment, `docs.deleted = 0`. Sinon attendre et relancer, 120 s au plus. |

Elasticsearch garde les suppressions récentes tant qu'un bail de rétention les couvre. Ces baux sont
renouvelés toutes les 30 s, et la fusion passe avant son propre `flush`. Déduit des sources, non exécuté :
`InternalEngine.java:2104-2159`, `SoftDeletesPolicy.java:100-151`, `IndexService.java:1094-1101`.

**Écarts résiduels déjà connus** (`l7-score-parity-gate.md`) :

| Écart | Lignes |
|---|---|
| `Math.log` de Java et `ln` de Rust peuvent différer du dernier bit | 239-241 |
| Un même terme atteint par deux mots tolérants de ressemblance différente : Elasticsearch suit un ordre aléatoire, propre à chaque démarrage | 246-250 |
| Ordre d'addition des clauses après réécriture | 251-253 |
| Clause optionnelle à note constante (préfixe, intervalle) sans aucun résultat | 258-261 |
| Valeur `keyword` répétée dans un même document | 275-276 |

**Critère proposé.** Notes identiques au bit près après les quatre étapes. À défaut, chaque ligne différente
doit être rattachée à un écart de cette liste, avec les mêmes personnes par groupe de note et un écart
≤ 0,5 %. Une ligne sans explication bloque. En production, Elasticsearch garde ses propres morts : l'égalité
stricte n'y est pas atteignable, même avec un moteur correct.

### 3.8 Risques de la fusion complète

| Risque | Mesure prise |
|---|---|
| **Disque : ≈ +10,5 Go temporaires** (calcul). Anciens et nouveaux segments coexistent jusqu'au commit, soit ≈ 27 Go en tout. | Prévoir au moins 30 Go libres au-delà de l'index sur la machine de construction. |
| **Mémoire : `unknown`.** La fusion garde en RAM toutes les listes du plus gros champ (`postings.rs:2192`). C'est ce qui avait imposé la limite de 7 M documents, après un arrêt sous 4 Gio (`docs/paper/design-segments-pic-borne-2026-07-05.md:444-455`). | Jamais sous 4608 Mio. À lancer sur la machine de construction, avec relevé de la pointe. |
| **Délai HTTP.** La fusion dure plusieurs minutes : un client ou un relais peut couper avant la réponse. | Le travail continue côté serveur. Suivre les jauges, puis relancer : l'appel est idempotent. |
| Dépassement d'un compteur 32 bits à cette taille | Écarté : le compteur est contrôlé par champ et la fusion échoue proprement (`postings.rs:2141-2148`). |

---

## 4. Tests

**Préalable commun : un corpus de test à la forme de la production.** Le lot de parité actuel
(`slice-10000-backend.ndjson.gz`) contient 9 958 âges, tous entiers, et 10 000 identifiants, tous distincts.
Il est trop petit pour épuiser le plafond. Il ne pouvait donc montrer aucun des trois défauts. Un générateur
unique, en Rust, produit des âges en `87.0`, 0,54 % de lignes en double, `PAYS_DECES` presque constant et
plusieurs segments, avec `tests/matchid_compat/deces/mapping_real.json`.

| Test | Où | Bloque une PR ? | Échoue sur `d45c0f5` ? |
|---|---|---|---|
| T1a, T2a, T3a | tâche `test` actuelle de `ci.yml` | oui | oui |
| T1b, réglages de l'image | tâche `test` actuelle | oui | oui |
| T1b mémoire, T2b | nouvelle tâche release, 20 min | T2b oui ; T1b après calibrage | T2b oui |
| T3b | `es-oracle.yml` | oui | oui |
| T2c | VM b3-32 | non | sans objet |

### 4.1 Démarrage

**T1a — le plafond couvre l'index de production, fusion comprise**

- Fichier : `postings.rs`, module de tests.
- Commande : `cargo test --locked -p surch-index --lib integrity_cap_covers_the_production_index`
- Seuils : chaque valeur doit rester ≤ `P2_INTEGRITY_MAX_BYTES`. Les quantités sont celles de l'index du
  31/12, plus ≈ 25 % de marge.

| Situation | Calcul | Valeur |
|---|---|---|
| Régime établi | `p2_integrity_bound(5_120, 160_000_000, 170_000_000)` | 46,98 Mio (49,26 Mo) |
| Fusion complète | `p2_integrity_bound(5_120, 160_000_000, 330_000_000)` | 58,90 Mio (61,76 Mo) |
| Fusion complète et 8 scellements | ligne précédente + 8 × `p2_integrity_bound(55, 4_000_000, 8_000_000)` | 70,43 Mio (73,85 Mo) |

- La fusion compte blocs + termes comme nombre de blocs (`document_index/integrity_budget.rs:101`), d'où
  330 M. Le partage du budget entre fusions et scellements a déjà son test
  (`document_index/integrity_budget.rs:143`).
- Aurait bloqué : 32 Mio, dès le 28/07. Bloque aussi 50 et 64 Mio.

**T1b, partie 1 — les réglages sont dans l'image**

- Fichier : `crates/surch-api/tests/image_environment.rs` (nouveau). Il lit le `Dockerfile`, sans serveur.
- Commande : `cargo test --locked -p surch-api --test image_environment`
- Contrôles : `SURCH_IDMAP_DISK=1` présent, `SURCH_PREFIX_DISK=1` présent, et une ligne `_RJEM_MALLOC_CONF`
  toujours reconnue par l'expression de `ci.yml:87`. Retirer une seule variable le fait échouer.

**T1b, partie 2 — mémoire à la réouverture**

- Fichier : `crates/surch-api/tests/reopen_memory_budget.rs` (nouveau), 300 000 documents.
- Commande : `cargo test --release --locked -p surch-api --test reopen_memory_budget -- --nocapture`, dans une
  tâche séparée de `batch50-release` (`ci.yml:135-151`), déjà limitée à 20 minutes.
- Déroulé : un processus construit l'index. Deux autres le rouvrent, avec puis sans les réglages, et relèvent
  `RssAnon`. Modèles : `crates/surch-api/tests/file_descriptors.rs:27-51`,
  `crates/surch-api/tests/search_memory_limit.rs:38-46`.

| Contrôle | Seuil |
|---|---|
| Gain apporté par les deux réglages | ≥ 80 % de la taille du fichier `ids-*.ids` |
| Anonyme après ouverture, avec réglages | ≤ 1,1 fois la somme des `.seg`, plus une marge fixe |
| Champs en repli | 0 |

- Les seuils viennent des fichiers produits par le test. **Rien n'est extrapolé à 29 M documents** : le
  vocabulaire ne grandit pas en proportion. La marge fixe se règle sur cinq passages de CI. La tâche ne bloque
  qu'ensuite.
- Le repli ne peut pas apparaître à cette taille : c'est T1a qui le couvre.
- La pointe d'ouverture relève du lot C1, avec ses propres preuves (§1.6).

### 4.2 Recherche

**T2a — les valeurs entières donnent la même réponse par tous les chemins**

- Fichier : `search_l1c_tests.rs`.
- Commande : `cargo test --locked -p surch-api --lib integer_fields_coerce_like_elasticsearch`
- Piège à éviter : `both_paths` (`search_l1c_tests.rs:242-253`) joue d'abord le chemin général, qui incrémente
  le compteur de relecture. Remettre ce compteur à zéro **entre les deux passes**
  (`take_streaming_terms_served_for_test`, `search.rs:7941`), puis exiger 0 après la seconde.

| Valeurs indexées | Attendu |
|---|---|
| `87`, `87.0`, `"87"`, `"87.0"`, `"087"`, `"+87"` | Une seule clé, `87`, par le chemin rapide. `term` et `match` sur `87` ou `87.0` trouvent les six. |
| `"87.99999999999999999999"` en `short` | `88`, comme Elasticsearch, qui passe par un flottant |
| `8.5`, `-8.5`, `-0.5`, `-0.0`, `"-0"` | Clés `8`, `-8`, puis `0` pour les trois autres. `term: 8.5` ne trouve rien. |
| `127.5` en `byte`, `32767.5` en `short` | `127`, `32767` |
| `""`, `null` | Champ absent, chemin rapide conservé. Aucun groupe sur les deux chemins, `exists` faux, tri par `missing`. |
| `"   "` | Refusée : compteur de refus augmenté, `exists` vrai, `term: "   "` ne trouve rien, tri par `missing` |
| `[87.0, 88.0]` | Deux clés, par le chemin général |
| `[87.0, ""]`, puis `[""]` | Une seule clé, `87`. Pour `[""]` : aucun groupe, `exists` faux. |
| `[87.0, "abc"]` | Compteur de refus + 1 |
| `1e30`, `"abc"`, `true`, `"NaN"` | Refusées : chemin général, compteur de refus augmenté, `missing` pour le tri et `field_value_factor` |
| `40000` et `40000.0` en `short` | Refusées toutes les deux. `term: 40000` ne trouve rien. |
| `3000000000` et `3000000000.0` en `integer` | La première est gardée, et `term` la trouve. La seconde est refusée. |
| `"-9223372036854775808.9"`, `1e-1000000`, `9223372036854775808` en `long` | `-9223372036854775808`, `0`, refusée |

- Pour chaque ligne : `_search` et `_count` d'accord sur `term`, `terms`, `range` et `multi_match`. `match` se
  teste par `_search` seul : `_count` le refuse (`count.rs:360-364`). S'y ajoutent le tri, avec
  `missing: 87.0`, et `field_value_factor`.
- **Parcours de `_count`** (`count.rs:208-211`, `226-230`) : sur un document `87.0`, puis sur un document
  `[87.0, 88.0]`, `terms: [87]`, `bool.must` avec `term` et `range`, et `bool.must` avec `term` et `exists`
  rendent 1, comme `_search`. Exiger la valeur 1, pas seulement l'égalité : `d45c0f5` rend 0 des deux côtés.
- **Compteur de refus** : il augmente à l'écriture. Il ne bouge ni pendant une recherche, ni pendant une
  reconstruction, ni pendant une migration.
- Non-régression : `float`, `double` et `keyword` gardent `87.0`. Un sous-champ `keyword` d'un champ entier
  aussi. Un entier JSON au-delà de 2³¹ dans un champ `integer` ne change pas.
- `search_l1c_tests.rs:692-734` : retirer le cas `AGE_DECES: 8.5`, désormais servi par le chemin rapide.
  Garder les autres.

**T2a, compatibilité — un index v2 n'est jamais servi avec des termes contradictoires**

- Commande : `cargo test --locked -p surch-api --lib legacy_integer_segments`
- Fixture v2 : la fonction de la fixture v1 (`document_index/persist.rs:489-552`), avec la version en paramètre.
  À l'écriture, déclarer le champ `double` garde le terme `87.0` et le type « autre » ; le déclarer `integer`
  garde `40000` et le type « entier ». Enregistrer ensuite `short` dans le mapping. En v2, garder les termes
  vides des champs `keyword`, que la fixture v1 retire.

| Index v2 | Attendu |
|---|---|
| Âges déjà entiers | Ouverture sans migration. Après un `_refresh` sans écriture : tous les `.seg` en v3, mêmes `.pst` et `.sub`. |
| Le même, puis écriture de `[87.0, 88.0]`, `_refresh` et réouverture, seuil abaissé | Ni migration, ni refus |
| `87.0`, sous le seuil | Migration, puis `_search` = `_count` |
| `87.0`, au-dessus du seuil, abaissé pour le test | Refus d'ouvrir, répertoire intact |
| `40000` en `short`, enregistré « entier » | Champ non garanti : mêmes suites que `87.0` |

**T2b — la famille 829 à 841 reste sur le chemin rapide**

- Fichier : `crates/surch-api/tests/fuzzy_path_budget.rs` (nouveau), 200 000 documents, même tâche que T1b
  partie 2.
- Commande : `cargo test --release --locked -p surch-api --test fuzzy_path_budget -- --nocapture`
- **Contrôle bloquant, sans mesure de temps** : pour chacune des cinq formes, `surch_aggs_doc_values_total`
  augmente (`search_doc_values_aggs.rs:366`) et `surch_aggs_streaming_terms_total` ne bouge pas
  (`search.rs:7957`).
- Garde-fou souple : médiane de la forme 836 ≤ 3 fois celle de la forme 829, dans le même processus. Le 31/12,
  ce rapport dépassait 52.

**T2c — temps comparés à Elasticsearch, sur VM seulement**

- Fichier : `scripts/bench/fuzzy-vs-es.mjs` (nouveau, Node), lancé sur la VM b3-32.
- Commande : `node scripts/bench/fuzzy-vs-es.mjs http://127.0.0.1:7700 http://127.0.0.1:9200`
- Rapport : médiane, 95e et 99e centiles, maximum, par forme, sur trois passes alternées. Les seuils de temps
  se lisent ici. **Aucun ne bloque une PR** : le dépôt a déjà suspendu un contrôle de temps à cause du bruit
  des machines partagées (`ci.yml:153-156`).

### 4.3 Notes

**T3a, partie 1 — réécrire à l'identique ne change pas les notes après purge**

- Fichier : `search_l7_score_tests.rs`.
- Commande : `cargo test --locked -p surch-api --lib identical_rewrites_leave_scores_unchanged_after_purge`
- Déroulé : 2 000 documents, **publication et scellement**, puis 11 réécritures dans une seconde génération.
  Fusions automatiques coupées.
- Seuils : avant purge, au moins une note diffère et `docs.deleted = 11`. Après, 0 bit d'écart et
  `docs.deleted = 0`.

**T3a, partie 2 — la route `_forcemerge`**

- Fichier : `crates/surch-api/tests/forcemerge.rs` (nouveau), par HTTP.
- Commande : `cargo test --locked -p surch-api --test forcemerge`

| Contrôle | Attendu |
|---|---|
| `max_num_segments=1` | 200, réponse `_shards`, 1 segment, `docs.deleted` passe de 11 à 0 |
| Second appel | Aucune fusion lancée, mêmes fichiers de segment |
| Index vide, puis un seul segment sans mort | 200, aucune fusion |
| Un seul segment avec des morts | Réécrit, `docs.deleted = 0` |
| Réouverture juste après la réponse | 1 segment, 0 mort. Avec `flush=false` : ancienne disposition. |
| Alias sur deux index, nom inconnu | 200 avec `total: 2`, 404 |
| `only_expunge_deletes=false&max_num_segments=1` | 200, même effet que `max_num_segments=1` |
| `only_expunge_deletes=true&max_num_segments=1`, `max_num_segments=2`, `max_num_segments=abc`, `flush=maybe`, `wait_for_completion=false` | 400 |
| Jauge `surch_index_deleted_docs` | Même valeur que `docs.deleted`, puis 0 après suppression de l'index |
| Réécriture après une purge | `docs.deleted` remonte : le compteur n'est pas figé |
| Recherche par préfixe après purge | Aucun document mort |
| Recherche d'un terme seul après purge | Servie de nouveau par la lecture rapide (`state.rs:10989`) |

**T3a, partie 3 — le compteur, les indicateurs et les deux voies**

- Compteur : `cargo test --locked -p surch-index --lib unpurged_dead`, dans les modules de tests de
  `document_index/generation.rs`, `document_index/merge_lane.rs` et `document_index/persist.rs`.
- Voies de fusion et ancien index : `cargo test --locked -p surch-api --lib forcemerge_lanes`, dans
  `state_index_writer_tests.rs`, avec ses points d'arrêt `MergeBuild` et `MergeInstall`.

| Cas | Attendu |
|---|---|
| Segment v2 avec `doc_count = 0`, 950 vivants pour `next_doc_id_hint = 1000` | `unpurged_dead = 50`, `has_unpurged_dead` vrai, aucun mort rendu |
| Repli de l'attente pendant une fusion, avec un mort déjà au plan et un mort plus récent | Le premier ne compte pas, le second compte une fois |
| Réécriture par le chemin publié (`TombstoneMode::Published`), avant tout repli | `has_unpurged_dead` vrai, ancienne version jamais rendue |
| Document remplacé dans un même envoi | `has_tombstones` vrai, `has_unpurged_dead` faux, `docs.deleted = 0` |
| Écriture avec des morts en attente, puis réouverture | Même `docs.deleted` avant et après |
| `clear` sur un seul segment avec des morts | Compteur à 0, deux indicateurs faux |
| Fusion en série, sans mort en attente | `has_unpurged_dead` retombe à faux |
| `.seg` v3 dont le compteur dépasse portée − vivants | Ouverture refusée, fichier nommé |
| Fixture v1 | Toujours lisible |
| Petite fusion en cours, puis une autre en attente de son tour | `_forcemerge` attend la première. Une seule fusion complète, jamais refusée. |
| Commit pendant la fusion, avec puis sans `max_num_segments` | La fusion repart et se termine |
| Ancien index non scellé, puis ancienne base sans taille | Le premier est scellé puis purgé. La seconde : 400 pour `max_num_segments=1`. |

**Tests existants à adapter**

| Indicateur à lire | Tests |
|---|---|
| `has_unpurged_dead` : le test parle des listes | `search_cost_led_tests.rs:562`, `search_l1c_tests.rs:588`, `6152`, `search_doc_values_aggs_tests.rs:478` |
| `has_tombstones`, inchangé, ou les deux | `document_index/generation.rs:1612`, `1752`, `1818`, `document_index/persist.rs:2347`, `2355`, `2369` |
| Aucun, mais à relire : ils appellent `expunge_deletes` | `state_index_writer_tests.rs:1093`, `1149`, `1187`, `1247`, `2235`, `2244` |

**T3b — parité avec un vrai Elasticsearch** (`es-oracle.yml`)

- **Passe 7, notes.** 10 000 documents, `_refresh`, 54 réécritures dans un second envoi, procédure du §3.7 sur
  les deux moteurs, `docs.deleted = 0` exigé, `_refresh`, puis comparaison. Seuil : 0 divergence, notes au bit
  près.
- **Passe 8, entiers.** Petit lot avec `AGE_DECES` valant `87.0`, `8.5`, `-8.5`, `"87"`, `""` et
  `[87.0, 88.0]`. Requêtes `term`, `range`, agrégat, tri et `_count`. Seuil : 0 divergence.
- `b1_oracle` envoie aujourd'hui tout le lot en un seul `_bulk`
  (`crates/surch-demo/src/bin/b1_oracle.rs:532-570`). Lui ajouter `--rewrites` et `--force-merge`. Le lot de
  54 réécritures est à créer :

  ```bash
  ./target/release/b1_oracle --strict-hits --force-merge \
    --url-surch http://127.0.0.1:7706 --url-es http://127.0.0.1:9200 \
    --mapping tests/matchid_compat/deces/mapping_real.json \
    --slice tests/matchid_compat/deces/slice-10000-backend.ndjson.gz \
    --rewrites tests/matchid_compat/deces/slice-54-rewrites.ndjson.gz \
    --replay tests/matchid_compat/replays/deces_backend.json \
    --out reports/b1-oracle-rewrites.json
  ```

- Pour passer en PR, `es-oracle.yml` doit changer : déclencheur `pull_request` limité aux chemins du moteur,
  `cancel-in-progress: true` (ligne 39), version 1.91.1 de Rust comme `ci.yml:20` au lieu de `stable` (ligne
  63). Aucun seuil de temps. Durée par PR à mesurer.

### 4.4 Garde de campagne, avant sauvegarde et avant séries

Un script Node lit `/_prometheus_metrics` et `_cat/indices`, puis refuse de continuer si une ligne échoue. Il
aurait arrêté l'essai du 31/12 avant la sauvegarde.

| Contrôle | Attendu |
|---|---|
| `surch_postings_p2_fallback_fields` | 0 |
| `surch_postings_p2_hash_failures` | 0 |
| `surch_index_segment_count`, et segments d'Elasticsearch | 1 |
| `docs.deleted`, des deux côtés | 0 |
| `surch_integer_values_refused_total`, lu avant tout redémarrage | 0, série présente |

---

## 5. Réalisation

### 5.1 Ordre

1. **Étape A, sans code.** Rouvrir une copie de la sauvegarde du 31/12 avec l'image `d45c0f5`, les deux
   réglages et `RUST_LOG=info`, sous 4608 Mio. Le journal d'ouverture doit dire que les deux tables sont
   restées sur disque (`state.rs:12122-12128`). Lire ensuite un document, puis compter `term` sur `"87.0"` et
   sur `"87"` : cela donne la forme réelle de l'âge. Cette étape ne corrige ni la ligne 836 ni les notes.
2. **Écrire les tests** T1a, T1b partie 1, T2a et T3a. Ils doivent échouer sur `d45c0f5`.
3. **Lot 1, démarrage** : plafond, `Dockerfile`, scripts.
4. **Lot 2, format v3** : compteur de morts et conversion des entiers, **dans la même livraison**. Séparés,
   ils imposeraient deux reconstructions. Revue GPT : exactitude des données.
5. **Lot 3** : `_forcemerge`, `docs.deleted`, jauge, second indicateur.
6. **CI** : T1b partie 2, T2b, T3b.
7. **Construire l'index**, `_refresh`, `_forcemerge?max_num_segments=1`, garde de campagne, sauvegarde.
8. **Rejouer l'essai à 4608 Mio**, puis comparer les 409 recherches selon le §3.7.
9. **Mesurer le 95e centile** (§2.7). Décider ensuite du second correctif (§2.6).
10. **Lot C** (§1.6), pour descendre sous 1 Gio.

### 5.2 Fichiers à aligner

| Fichier | Changement |
|---|---|
| `deploy/bench-local/p2-gate.sh:341`, `342`, `727`, `729` | `33554432` → `134217728` |
| `deploy/bench-local/test-p3-harness.sh:563`, `564`, `653` | `33554432` et `33554433` → `134217728` et `134217729` |
| `deploy/bench-local/fair-ab.sh:176`, `deploy/bench-local/test-p3-telemetry.sh:553` | `32 * 1024 * 1024` → `128 * 1024 * 1024`. Une recherche de `33554432` ne les trouve pas. |
| `deploy/bench-local/fair-ab.sh:445`, `deploy/bench-local/p2-campaign.sh:257` | **Ne pas toucher** : `33554432` y est un budget d'écriture, sans rapport. |
| `deploy/bench-local/p2-gate.sh:13`, `p2-campaign.sh:570`, `583-584`, `test-p3-harness.sh:562`, `test-p3-campaign.sh:499` | Cible P3 de 17 Mio, **inchangée**. Elle échouera avec ≈ 40 Mo d'empreintes. Relever d'abord le besoin réel après fusion complète. |
| `scripts/bench/bulk-acceptance.ts:47` | `MALLOC_CONF` → `_RJEM_MALLOC_CONF` : le moteur ne lit pas le premier. |
| `docs/wp-d-matchid/l7-score-parity-gate.md:115`, `127-128`, `263-267` | Surch compte les `.raw` vides, et compte les morts jusqu'à la fusion. |
| `plan/p2-segmented-postings.md:111`, `123` | 32 → 128 Mio |
| `docs/ops/persistence.md:97-108`, `112-118` | `SEGM` = 3, compteur de morts, refus d'ouvrir, réécriture des `.seg` v2 au premier commit |

Les scripts `deploy/bench-local` tournent en CI (`ci.yml:93-112`) : les aligner dans le lot 1.

## 6. Corrections à apporter au diagnostic

| Passage | Correction |
|---|---|
| §1, plafond d'attente FIFO | Le 504 vient de la durée d'exécution, pas de la file. |
| §1, clause commune tolérante | La ligne 836 est lente à cause du champ agrégé. |
| §2, codes de sous-champs gardés en RAM | Ils sont vidés dès l'écriture sur disque (`document_index.rs:1905-1906`) et relus vides. |
| §2, liste des structures | Il manque les identifiants (1,32 Go), les tables en repli (≈ 1,8 Go) et les préfixes. |
| §3, digest du 29/12 perdu | Image `sha-a4e20efd`, digest `sha256:c1d26a9a9cc8…`. Les artefacts sont sur le poste (`/tmp/surch-p2-artifacts/`). |
| §4, 290 lignes conformes | 279 n'ont aucune note calculée, et les 11 autres ne sont pas expliquées : ce total ne prouve pas la justesse des notes. |

## 7. Non couvert

- `unknown` : segments, repli et réglages de l'index du 29/12 ; valeur de la jauge de repli et nombre de
  documents morts le 31/12 ; mémoire et durée d'une fusion complète à 29,36 M documents.
- `unverified` : tous les gains annoncés, en mémoire comme en temps. Aucun n'est mesuré.
- `unverified` : la forme réelle de `AGE_DECES`. Ni `87.0` ni une chaîne n'ont été relus dans l'index.
- `unverified` : la procédure Elasticsearch du §3.7, déduite des sources.
- `unverified` : le contenu des 11 recherches conformes ni triées ni en `size: 0` (§3.1).
- `unverified` : la réponse d'Elasticsearch quand un index d'un alias échoue pendant `_forcemerge` (§3.6), et la
  durée de la réécriture en v3 des `.seg` v2 (§2.5).
- `partial` : usage de `_doc` et `_mget` par matchID. Sources lues : deces-backend, copie `matchID-node24`,
  commit `9899837f` (`runRequest.ts:25-74`, `status.controller.ts:68-75`, `buildRequest.ts:99-111`). Les
  autres clients n'ont pas été examinés.
- Lots séparés : rejet 400 des documents mal formés, purge des préfixes et des colonnes, `_forcemerge` sans
  nom d'index, écriture dans un index restauré.

## 8. Résumé

- **P0-1, entiers : levé.** Conversion en un seul point, l'analyseur du champ, commun à l'index, au miroir
  `_source`, aux types de valeurs et aux requêtes. Règle écrite par type. Segments en format v3 : le nouveau
  binaire refuse la sauvegarde du 31/12, que seule l'image `d45c0f5` ouvre, étape A comprise.
- **P0-2, morts : levé.** Compteur de morts non purgés par segment, enregistré en v3 : `docs.deleted` revient
  à 0, la purge devient idempotente, les lectures rapides se rouvrent. Les préfixes restent filtrés. Contrat
  complet de `_forcemerge`, manifeste écrit avant la réponse.
- **P0-3, mémoire : arbitré, sans contestation.** Critère immédiat : étape B, ≈ 1,5 Go sous 4608 Mio (calcul).
  Moins de 1 Gio : lot C séparé, conçu en entier.
- **Relecture ciblée, 13 points : levés ou tranchés.** `_count` compare les termes convertis. `"   "` est
  refusée, comme un entier hors plage en `byte` ou `short`. Les refus se comptent à l'écriture seule. Le premier
  commit réécrit en v3 les `.seg` v2. Le compteur de morts n'est jamais trop bas, à l'ouverture comme pendant
  une fusion. `_forcemerge` prend les deux voies, repart après un commit et scelle d'abord un très ancien index.
- **Correctifs.** Plafond à 128 Mio, justifié par la fusion : 58,90 Mio (et non 61,5, confusion Mo/Mio du
  verdict), 70,43 Mio avec huit scellements. Aucune promesse sur le 95e centile : l'étape B lève deux verrous
  mais ajoute 30 à 60 ms de médiane (relevé local). Un seul segment exigé des deux côtés pour comparer les
  notes. La fusion complète demande ≈ 10,5 Go de disque et ne se lance jamais sous 4608 Mio.
- **Tests.** T1a couvre la fusion, T1b lit le `Dockerfile` et calibre ses seuils mémoire avant de bloquer. T2a
  couvre tous les chemins et les anciens index, T2b bloque sur le chemin servi et non sur le temps, T2c passe
  sur VM. T3a teste la route par HTTP, T3b compare à Elasticsearch après réécritures et sur des âges à
  virgule.
- **Reste à établir.** Forme réelle de `AGE_DECES`, coût d'une fusion complète, tous les gains. Nouvelle
  validation avant de coder.
