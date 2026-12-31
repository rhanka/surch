#!/usr/bin/env bash
# fair-ab.sh — A/B LOCAL ÉQUITABLE Surch vs Elasticsearch, pinné cgroup v2.
#
# Objectif : mesurer honnêtement les 4 axes (RAM sous limite, latence, indexation,
# disque) avec des conditions STRICTEMENT équivalentes — ES déborde sur mem+CPU
# tant qu'il peut, donc sans cap dur c'est de la triche. On pin donc :
#   - CPU  : --cpuset-cpus identique aux deux moteurs (cœurs physiques dédiés)
#   - RAM  : --memory=M --memory-swap=M (swap conteneur OFF -> OOM contenu, hôte safe)
#   - ES   : Xmx=Xms=M/2 (l'autre moitié = mmap Lucene = page-cache, l'exact
#            équivalent du page-cache disque de Surch -> combat loyal)
# Les moteurs tournent EN SÉQUENCE (pas de contention croisée), même corpus brut
# INSEE indexé from-scratch dans les deux (inclut l'axe indexation).
#
# Sécurité session : --memory-swap=--memory => un dépassement tue le CONTENEUR,
# jamais l'hôte. On laisse aussi la moitié des cœurs à l'hôte+session.
#
# Usage :
#   MEM_LIMIT=1024m CORPUS_LINES=200000 POSTINGS_DISK=1 ./fair-ab.sh
#   (sweep : boucler sur MEM_LIMIT ex 768m 1024m 1536m 2g pour le plancher de survie)
set -uo pipefail
export LC_ALL=C   # décimales en point, pas virgule (parsing latence/heap)

# MEM_LIMIT (ex 4g, 1536m) -> Mio entiers
# NB : classes [gG] explicites — IGNORECASE est un gawk-isme ignoré par mawk (défaut Ubuntu),
# "3G" y était lu comme 3 Mio.
mem_to_mib(){ echo "$1" | awk '{v=$0; if(v ~ /[gG]/){sub(/[gG].*/,"",v); print int(v*1024)} else {sub(/[mM].*/,"",v); print int(v)}}'; }

# ---- paramètres (env) ----
CPUSET="${CPUSET:-0-7,16-23}"          # 8 cœurs physiques (threads N & N+16), 8 restants pour l'hôte
MEM_LIMIT="${MEM_LIMIT:-2g}"           # cap cgroup identique aux deux
CORPUS_LINES="${CORPUS_LINES:-100000}" # nb de docs indexés (head du fichier INSEE)
DATA_FILE="${DATA_FILE:-$HOME/Téléchargements/deces-2025.txt}"
ES_IMAGE="${ES_IMAGE:-docker.elastic.co/elasticsearch/elasticsearch:8.6.1}"
# Défaut = image du run "28M@4g PASS" (commit ea86930, doc-only ; code = b795b10) : la précédente
# (sha-69668db4..., commit [ci-k8s] antérieur à [segments S3] ac3f12a) est stale et n'expose PAS
# encore la gauge surch_index_segment_count -> segment_count/2a resterait toujours null avec elle.
SURCH_IMAGE="${SURCH_IMAGE:-ghcr.io/rhanka/surch:sha-a5ec1ae9afb97a2a6be103b5586f1b5baa61d83e}"
POSTINGS_DISK="${POSTINGS_DISK:-1}"    # Surch : 1 = read-path disque (C1b)
OUT_DIR="${OUT_DIR:-$HOME/.cache/fair-ab/$(printf '%s' "$MEM_LIMIT")}"   # HORS /tmp : tmpfs = RAM hôte
# Le feeder matérialise une copie complète du bulk avant le premier envoi. Ce
# bind mount évite donc l'overlay Docker ; le défaut suit OUT_DIR, usuellement
# sur le disque système, et non le data-root Docker monté séparément sur VM.
# Le répertoire choisi doit être sur un système de fichiers distinct du
# data-root : le préflight refuse sinon un déplacement qui ne résoudrait rien.
FEEDER_TMP_DIR="${FEEDER_TMP_DIR:-$OUT_DIR/feeder-tmp}"
FEEDER_TMP_MARGIN_MIB="${FEEDER_TMP_MARGIN_MIB:-512}"
PROBE_REQUESTS="${PROBE_REQUESTS:-1000}"
REFRESH_EACH="${REFRESH_EACH:-0}"   # 1 = refresh après chaque chunk (counts corrects ; Surch perd sinon ~1 chunk sous bulk rapide)
# ---- sonde random / cold (front #1 "latence honnête", brainstorm-4-fronts-2026-07-09.md b1) ----
PROBE_NAMES_N="${PROBE_NAMES_N:-10000}"          # 1a : taille de l'échantillon probe_names.tsv
# PROBE_FIELD_NOM/PROBE_FIELD_PRENOMS : clés JSON à extraire des docs $BULK pour peupler les
# sondes fixe/random ET construire leurs requêtes (mêmes clés = c'est le champ ES réellement mappé).
# Défaut = schéma du builder awk interne ("nom"/"prenoms"). Pour un BULK_FILE au schéma matchID
# réel (ex. deces-1.36M.ndjson / deces-28M.ndjson, mapping deces-mapping.json), passer
# PROBE_FIELD_NOM=NOM PROBE_FIELD_PRENOMS=PRENOMS — sans cela les sondes requêteraient un champ
# absent de la mapping et retourneraient zéro hit. La sonde fixe doit elle aussi suivre ce réglage.
PROBE_FIELD_NOM="${PROBE_FIELD_NOM:-nom}"
PROBE_FIELD_PRENOMS="${PROBE_FIELD_PRENOMS:-prenoms}"
PROBE_FIXED_TERM="${PROBE_FIXED_TERM:-MARTIN}"
COLD_PROBE="${COLD_PROBE:-1}"       # 1c : 1 = tenter la sonde cold (memory.reclaim cgroup v2), 0 = off
COLD_PROBE_REQUESTS="${COLD_PROBE_REQUESTS:-50}" # protocole L2 : reclaim avant chacune des 50 requêtes
# Seuil fixe du protocole L2 : le cache file résiduel doit être <= 4 MiB ou
# <= 20 % de la valeur avant reclaim, selon la borne la moins stricte.
COLD_FILE_CACHE_FLOOR_BYTES=4194304
# ---- sonde froide RÉALISABLE : ce qu'on demande, ce qu'on mesure, ce qu'on exige ----
# Un hôte SANS SWAP est le cas NOMINAL d'un banc de bases de données, pas une
# exception. Sans swap, tout l'anonyme est IRRÉCUPÉRABLE : le cgroup ES porte
# ~3,7 Gio de tas JVM que le noyau ne peut pas évincer. Écrire dans
# `memory.reclaim` une cible calculée sur `memory.current` revenait donc à
# demander une quantité physiquement inatteignable ; et même en visant `file`,
# demander 100 % du cache est la limite EXACTE du réalisable (une part est à tout
# instant sale, en écriture différée ou mappée active) : le noyau rend EAGAIN.
# Mesuré sur VM (noyau 6.8.0-136) : ES échouait au 11e reclaim sur 50, surch au
# 28e dans le run témoin.
#
# COLD_RECLAIM_REQUEST_PERCENT : part du cache `file` réellement DEMANDÉE au
#   noyau à chaque tentative. 90 % laisse au noyau une marge de 10 points de
#   pages non évinçables à cet instant, au lieu de le placer sur sa borne.
# COLD_RECLAIM_MIN_EVICTED_PERCENT : seuil PRÉ-ENGAGÉ d'acceptation, mesuré
#   AVANT/APRÈS sur `memory.stat file`. C'est exactement le critère de résidu
#   historique du harnais (`file_after <= file_before / 5`), inchangé : ce qui
#   change est qu'un EAGAIN n'est plus fatal EN SOI — seule compte la fraction
#   RÉELLEMENT évincée. Un reclaim qui rend EAGAIN après avoir évincé 95 % du
#   cache décrit une sonde froide, pas un échec.
# Les deux valeurs sont IDENTIQUES pour les deux moteurs (globales du run),
# publiées dans les deux scorecards, et journalisées tentative par tentative.
COLD_RECLAIM_REQUEST_PERCENT="${COLD_RECLAIM_REQUEST_PERCENT:-90}"
COLD_RECLAIM_MIN_EVICTED_PERCENT="${COLD_RECLAIM_MIN_EVICTED_PERCENT:-80}"
# 1 = un axe froid invalide fait aussi tomber le run entier (comportement
# historique). 0 (défaut) = l'axe froid est invalidé SEUL, nommément, dans
# `<moteur>.json` et `cold-axis.json` ; les axes latence chaude, indexation et
# disque restent jugés sur leurs propres preuves. Un noyau sans
# `memory.reclaim` (< 5.19) ne doit pas détruire trois axes mesurés.
COLD_AXIS_REQUIRED="${COLD_AXIS_REQUIRED:-0}"
# Profil L2 benchmark-only : OFF par défaut. A 1, le runner passe un chemin
# explicite dans le volume Surch pour un JSONL borné, exporté par phase.
SURCH_SOURCE_FETCH_PROFILE="${SURCH_SOURCE_FETCH_PROFILE:-0}"
SURCH_SOURCE_FETCH_PROFILE_FILE="${SURCH_SOURCE_FETCH_PROFILE_FILE:-/tmp/surch-source-fetch-profile.jsonl}"
# ---- D1 : compression `_source` par blocs OU par document (témoin disque) ----
# Le moteur lit DEUX drapeaux (crates/surch-api/src/state.rs) :
#   - `SURCH_SOURCE_COMPRESS`      (`source_compress_enabled`, state.rs:695) — maître, absent/0 = brut ;
#   - `SURCH_SOURCE_COMPRESS_MODE` (`source_block_mode_enabled`, state.rs:716) — `doc` = zstd PAR
#     DOCUMENT (le TÉMOIN du chantier D1), toute autre valeur OU ABSENCE = blocs de 16 Kio (défaut D1).
# Le harnais n'accepte que `doc` ou `block` : une faute de frappe (`bloc`, `docs`, `DOC ` avec espace)
# serait lue « blocs » par le moteur et rendrait le témoin par-document silencieusement inatteignable
# — exactement le mode d'échec que ce lot doit fermer.
SURCH_SOURCE_COMPRESS_MODE="${SURCH_SOURCE_COMPRESS_MODE:-}"
# ---- C2 : preuve d'activation du chemin `match` mono-terme streamé ----
# `AppState::single_term_match_topk_streamed` est gardé par le plafond d'intégrité P2
# (`document_index.rs`) : au-delà, il DÉCLINE SILENCIEUSEMENT et le chemin historique
# `topk_scored_documents_reference` s'exécute — la mesure porterait alors sur l'ancien code.
# Le compteur `surch_dbg_c2_single_term_stream_total` (crates/surch-api/src/search.rs:2470,
# +1 par requête RÉELLEMENT servie par le chemin streamé, `size:0` compris) est la seule preuve.
#   `stream`    : le chemin DOIT servir les `match` mono-terme de chaque phase ;
#   `reference` : il ne doit en servir AUCUN (image antérieure à C2, ou témoin volontaire) ;
#   `off`       : aucun scrape ni gate (interdit quand P2_MEASURE=1).
SURCH_C2_STREAM_EXPECT="${SURCH_C2_STREAM_EXPECT:-off}"
SURCH_C2_STREAM_METRIC="surch_dbg_c2_single_term_stream_total"
# ---- C1 : élagage du flux et terminaison anticipée maxscore ----
# NOMS RÉELS DU MOTEUR. Deux des quatre noms employés dans les briefs de
# campagne n'existent sous aucune forme dans le code :
#   surch_dbg_c1_scored_total      -> surch_dbg_c1_stream_docs_scored_total
#                                     (crates/surch-api/src/state.rs:6117)
#   surch_dbg_c1_early_stop_total  -> surch_dbg_c1_maxscore_early_stop_total
#                                     (crates/surch-api/src/search.rs:2822)
# Les deux autres sont surch_dbg_c1_stream_docs_pruned_total (state.rs:6118) et
# surch_dbg_c1_maxscore_blocks_skipped_total (search.rs:2824).
# `metrics::counter!` ne crée la série qu'au PREMIER incrément : un compteur
# jamais déclenché — ou un nom faux — est ABSENT de l'export, et `p2_counter_value`
# rendrait « 0 ». Ce zéro-là est indiscernable d'un zéro mesuré : c'est le faux
# vert que ce lot ferme. Ici, `absent` n'est JAMAIS `0` — la valeur publiée est
# `null` et le statut est `absent`.
#   off     : aucun scrape C1 (défaut, comportement historique) ;
#   observe : scrape et publication par phase, aucune invalidation ;
#   require : un compteur REQUIS absent ou illisible en fin de phase invalide la
#             mesure, nommément.
SURCH_C1_EXPECT="${SURCH_C1_EXPECT:-off}"
SURCH_C1_METRICS_REQUIRED="${SURCH_C1_METRICS_REQUIRED:-surch_dbg_c1_stream_docs_scored_total surch_dbg_c1_stream_docs_pruned_total}"
# Optionnels ASSUMÉS : sur 3 000 requêtes du smoke 1,36 M, blocks_skipped n'a
# bougé que 331 fois et early_stop n'est apparu dans AUCUN scrape. Les exiger
# rendrait tout run rouge ; les taire les rendrait indiscernables de zéro. Ils
# sont donc scrapés, publiés avec le statut `absent`, et jamais fatals.
SURCH_C1_METRICS_OPTIONAL="${SURCH_C1_METRICS_OPTIONAL:-surch_dbg_c1_maxscore_blocks_skipped_total surch_dbg_c1_maxscore_early_stop_total}"
# Réconciliation de la ventilation disque par composant (besoin 4) : la somme des
# composants doit retrouver le `du` du volume, à la tolérance de bloc/arrondi près.
DISK_VENTILATION_TOLERANCE_MIB="${DISK_VENTILATION_TOLERANCE_MIB:-16}"
DISK_VENTILATION_TOLERANCE_PERCENT="${DISK_VENTILATION_TOLERANCE_PERCENT:-1}"
# SURCH_ENV_FILE : fichier `docker --env-file` passé au seul conteneur Surch (ex. SURCH_DATA_DIR,
# clés S3 SURCH_S3_CLIENT_DEFAULT_*), pour que les secrets ne figurent jamais sur la ligne de
# commande. Vide = comportement historique.
SURCH_ENV_FILE="${SURCH_ENV_FILE:-}"
HOLD_SECONDS="${HOLD_SECONDS:-0}"   # après mesures, tient le conteneur N s avant teardown (permet
                                     # à artillery-replay.sh de se brancher sur le réseau fair-ab, 1d)
# BULK_FILE   : NDJSON pré-construit (lignes alternées action/doc) indexé TEL QUEL (bypass builder awk interne).
# MAPPING_FILE: JSON de mapping ES appliqué à la création de l'index deces_bench (au lieu du mapping minimal en dur).
# Non fournis => comportement inchangé (builder awk + mapping minimal).
BULK_FILE="${BULK_FILE:-}"
MAPPING_FILE="${MAPPING_FILE:-}"
BULK_RETRIES="${BULK_RETRIES:-3}"   # nb de tentatives par chunk avant échec dur
# P2 est un protocole fermé, volontairement opt-in : les usages historiques
# (L1/L2 et comparaison ES) gardent donc exactement leur comportement par
# défaut. Le pilote p2-campaign.sh active cette voie pour les neuf mesures.
P2_MEASURE="${P2_MEASURE:-0}"
P2_VARIANT="${P2_VARIANT:-}"          # A = avant P2, B = P2, C = P3
P2_INPUT_DIR="${P2_INPUT_DIR:-$OUT_DIR/p2-inputs}"
P2_PAIR_COUNT="${P2_PAIR_COUNT:-1000}" # 1000 full ; 100 seulement pour le smoke
P2_WARM_TERM_COUNT="${P2_WARM_TERM_COUNT:-200}"
# Le mix historique bool/match 50/50 reste disponible seulement pour rejouer
# son effet produit. Il ne participe jamais au témoin causal ni à ses gates.
P2_REPLAY_MIX_5050="${P2_REPLAY_MIX_5050:-0}"
P2_EXPECTED_DOCS="${P2_EXPECTED_DOCS:-28917511}"
P2_REQUIRED_SEGMENTS="${P2_REQUIRED_SEGMENTS:-12}"
P2_SEGMENT_GATE="${P2_SEGMENT_GATE:-exact}" # exact (full) ou minimum (smoke)
P2_CPU_STEAL_MAX_PERCENT="${P2_CPU_STEAL_MAX_PERCENT:-1}"
P2_REQUIRE_P3_INTEGRITY="${P2_REQUIRE_P3_INTEGRITY:-1}"
P2_INTEGRITY_MAX_BYTES=$((128 * 1024 * 1024))
P2_EXECUTION_ID="${P2_EXECUTION_ID:-}"
P2_ASCIIFOLD_AWK="${P2_ASCIIFOLD_AWK:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/p2-asciifold.awk}"
# v4 : les ensembles NOM sont maintenant identifiés par le terme réellement
# analysé. Les entrées v3, validées sur la chaîne brute, sont refusées : les
# réutiliser rendrait possible une collision de postings entre ``Dupont`` et
# ``DUPONT``.
P2_PROTOCOL_VERSION="p2-segmented-postings-v4-termes-analyses"
# Déclaré ici aussi parce que P2 refuse explicitement un bypass avant le
# bloc historique de préflight qui consomme cette variable.
PREFLIGHT_FORCE="${PREFLIGHT_FORCE:-0}"
NET="fair-ab-net"

log(){ printf '\033[1;36m[fair-ab]\033[0m %s\n' "$*"; }
err(){ printf '\033[1;31m[fair-ab]\033[0m %s\n' "$*" >&2; }
mkdir -p "$OUT_DIR" || { err "création OUT_DIR impossible : $OUT_DIR"; exit 1; }
mkdir -p "$FEEDER_TMP_DIR" || { err "création FEEDER_TMP_DIR impossible : $FEEDER_TMP_DIR"; exit 1; }
FEEDER_TMP_DIR=$(readlink -f "$FEEDER_TMP_DIR") || { err "résolution FEEDER_TMP_DIR impossible : $FEEDER_TMP_DIR"; exit 1; }
case "$FEEDER_TMP_MARGIN_MIB" in ''|*[!0-9]*) err "FEEDER_TMP_MARGIN_MIB doit être un entier en Mio"; exit 1;; esac
case "$PROBE_REQUESTS" in ''|*[!0-9]*) err "PROBE_REQUESTS doit être un entier positif"; exit 1;; esac
[ "$PROBE_REQUESTS" -gt 0 ] || { err "PROBE_REQUESTS doit être > 0"; exit 1; }
# ---- D1 : mode d'écriture `_source`, refusé dès qu'il serait ambigu ----
case "$SURCH_SOURCE_COMPRESS_MODE" in
  ''|doc|block) ;;
  *) err "SURCH_SOURCE_COMPRESS_MODE doit valoir doc (témoin par-document) ou block (défaut D1) — reçu « $SURCH_SOURCE_COMPRESS_MODE » ; toute autre valeur serait lue « blocs » par le moteur"; exit 1;;
esac
if [ -n "$SURCH_SOURCE_COMPRESS_MODE" ] && [ "${SURCH_SOURCE_COMPRESS:-}" != "1" ]; then
  err "SURCH_SOURCE_COMPRESS_MODE=$SURCH_SOURCE_COMPRESS_MODE sans SURCH_SOURCE_COMPRESS=1 : le moteur ignorerait le mode (source_block_mode_enabled n'a d'effet que si source_compress_enabled), l'A/B disque D1 serait un faux témoin"
  exit 1
fi
# Mode réellement écrit par le moteur, reconstitué depuis les deux drapeaux comme
# `source_write_mode()` (state.rs:727). Il est inscrit dans la scorecard : aucun
# lecteur ne doit avoir à redéduire un défaut implicite.
if [ "${SURCH_SOURCE_COMPRESS:-}" = "1" ]; then
  SURCH_SOURCE_WRITE_MODE="${SURCH_SOURCE_COMPRESS_MODE:-block}"
else
  SURCH_SOURCE_WRITE_MODE="raw"
fi
case "$SURCH_C2_STREAM_EXPECT" in
  off|stream|reference) ;;
  *) err "SURCH_C2_STREAM_EXPECT doit valoir off, stream ou reference"; exit 1;;
esac
if [ "$SURCH_C2_STREAM_EXPECT" != "off" ]; then
  [ -r "$P2_ASCIIFOLD_AWK" ] || {
    err "preuve C2 : table asciifolding introuvable ($P2_ASCIIFOLD_AWK) — la borne basse de requêtes mono-token ne peut pas être calculée"; exit 1;
  }
  printf '%s' "$PROBE_FIXED_TERM" | awk '/^[A-Za-z0-9]+$/ { ok = 1 } END { exit !ok }' || {
    err "preuve C2 : PROBE_FIXED_TERM doit être mono-token ASCII (la phase fixe est la seule dont l'attente C2 est EXACTE)"; exit 1;
  }
fi
case "$DISK_VENTILATION_TOLERANCE_MIB" in ''|*[!0-9]*) err "DISK_VENTILATION_TOLERANCE_MIB doit être un entier en Mio"; exit 1;; esac
case "$DISK_VENTILATION_TOLERANCE_PERCENT" in ''|*[!0-9]*) err "DISK_VENTILATION_TOLERANCE_PERCENT doit être un entier"; exit 1;; esac
case "$P2_MEASURE" in 0|1) ;; *) err "P2_MEASURE doit valoir 0 ou 1"; exit 1;; esac
if [ "$P2_MEASURE" = "1" ]; then
  [ "$P2_VARIANT" = "A" ] || [ "$P2_VARIANT" = "B" ] || [ "$P2_VARIANT" = "C" ] || {
    err "P2_VARIANT doit valoir A, B ou C quand P2_MEASURE=1"; exit 1;
  }
  [[ "$P2_EXECUTION_ID" =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$ ]] || {
    err "P2_EXECUTION_ID UUID v4 obligatoire quand P2_MEASURE=1"; exit 1;
  }
  [ -r "$P2_ASCIIFOLD_AWK" ] || {
    err "table asciifolding P2 introuvable: $P2_ASCIIFOLD_AWK"; exit 1;
  }
  case "$P2_REQUIRE_P3_INTEGRITY" in 0|1) ;; *) err "P2_REQUIRE_P3_INTEGRITY doit valoir 0 ou 1"; exit 1;; esac
  case "$P2_PAIR_COUNT:$P2_WARM_TERM_COUNT" in *[!0-9:]*|:*|*::*) err "P2_PAIR_COUNT/P2_WARM_TERM_COUNT invalides"; exit 1;; esac
  [ "$P2_WARM_TERM_COUNT" -eq 200 ] || {
    err "protocole P2 invalide : P2_WARM_TERM_COUNT doit rester 200"; exit 1;
  }
  case "$P2_REPLAY_MIX_5050" in 0|1) ;; *) err "P2_REPLAY_MIX_5050 doit valoir 0 ou 1"; exit 1;; esac
  [ "$PROBE_REQUESTS" -eq $(( 2 * P2_PAIR_COUNT )) ] || {
    err "protocole P2 invalide : PROBE_REQUESTS doit valoir 2 × P2_PAIR_COUNT (reçu $PROBE_REQUESTS pour $P2_PAIR_COUNT paires)"; exit 1;
  }
  [ "$COLD_PROBE_REQUESTS" = "50" ] || {
    err "protocole P2 invalide : COLD_PROBE_REQUESTS doit rester 50 (reçu $COLD_PROBE_REQUESTS)"; exit 1;
  }
  # Cold reste tenté par défaut, mais n'est plus une précondition des quatre
  # phases chaudes. Son reclaim dépend des droits cgroup de l'hôte, alors que
  # warm/fixed/random/no_source conservent à elles seules la comparaison A/B
  # identique, le routage et la parité qui fondent la validité P2.
  [ "$COLD_PROBE" = "0" ] || [ "$COLD_PROBE" = "1" ] || {
    err "protocole P2 invalide : COLD_PROBE doit valoir 0 ou 1"; exit 1;
  }
  [ "$PREFLIGHT_FORCE" = "0" ] || {
    err "protocole P2 invalide : PREFLIGHT_FORCE=1 contourne le garde-fou mémoire"; exit 1;
  }
  [ "$SURCH_SOURCE_FETCH_PROFILE" = "0" ] || {
    err "protocole P2 invalide : SURCH_SOURCE_FETCH_PROFILE doit rester à 0"; exit 1;
  }
  [ -n "$BULK_FILE" ] && [ -n "$MAPPING_FILE" ] || {
    err "protocole P2 : BULK_FILE et MAPPING_FILE explicites sont obligatoires"; exit 1;
  }
  # Aucun défaut implicite sous protocole fermé : l'opérateur DÉCLARE le chemin
  # C2 attendu et le mode d'écriture `_source`. Un défaut silencieux rendrait
  # possible exactement les deux faux négatifs que ce lot ferme (chemin C2
  # décliné sans que rien n'échoue ; témoin D1 par-document inatteignable).
  [ "$SURCH_C2_STREAM_EXPECT" = "stream" ] || [ "$SURCH_C2_STREAM_EXPECT" = "reference" ] || {
    err "protocole P2 invalide : SURCH_C2_STREAM_EXPECT doit être déclaré à stream (le chemin C2 doit servir chaque match mono-terme) ou reference (image antérieure à C2)"; exit 1;
  }
  [ -n "$SURCH_SOURCE_COMPRESS_MODE" ] || {
    err "protocole P2 invalide : SURCH_SOURCE_COMPRESS_MODE doit être déclaré (doc = témoin D1 par-document, block = D1 par blocs)"; exit 1;
  }
  # Le seuil froid est PRÉ-ENGAGÉ : sous protocole fermé il ne se négocie pas en
  # cours de campagne, sinon « le froid a réussi » ne voudrait plus rien dire.
  [ "$COLD_RECLAIM_REQUEST_PERCENT" = "90" ] && [ "$COLD_RECLAIM_MIN_EVICTED_PERCENT" = "80" ] || {
    err "protocole P2 invalide : le seuil froid pré-engagé est COLD_RECLAIM_REQUEST_PERCENT=90 / COLD_RECLAIM_MIN_EVICTED_PERCENT=80 (reçu $COLD_RECLAIM_REQUEST_PERCENT / $COLD_RECLAIM_MIN_EVICTED_PERCENT)"; exit 1;
  }
  # Le scrape C1 ajoute des requêtes Prometheus hors fenêtre chronométrée ; le
  # protocole P2 a ses propres bornes de phase et ne les accueille pas.
  [ "$SURCH_C1_EXPECT" = "off" ] || {
    err "protocole P2 invalide : SURCH_C1_EXPECT doit rester off sous P2_MEASURE=1 (reçu $SURCH_C1_EXPECT)"; exit 1;
  }
fi
case "$SURCH_C1_EXPECT" in
  off|observe|require) ;;
  *) err "SURCH_C1_EXPECT doit valoir off, observe ou require (reçu $SURCH_C1_EXPECT)"; exit 1;;
esac
if [ "$SURCH_C1_EXPECT" != "off" ]; then
  for _c1_metric in $SURCH_C1_METRICS_REQUIRED $SURCH_C1_METRICS_OPTIONAL; do
    case "$_c1_metric" in
      [a-zA-Z_]*) ;;
      *) err "nom de compteur C1 invalide : $_c1_metric"; exit 1;;
    esac
    case "$_c1_metric" in
      *[!a-zA-Z0-9_]*) err "nom de compteur C1 invalide : $_c1_metric"; exit 1;;
    esac
  done
  [ -n "$SURCH_C1_METRICS_REQUIRED" ] || {
    err "SURCH_C1_EXPECT=$SURCH_C1_EXPECT sans SURCH_C1_METRICS_REQUIRED : une attente vide serait un vert gratuit"; exit 1;
  }
fi
case "$COLD_RECLAIM_REQUEST_PERCENT" in ''|*[!0-9]*) err "COLD_RECLAIM_REQUEST_PERCENT doit être un entier"; exit 1;; esac
case "$COLD_RECLAIM_MIN_EVICTED_PERCENT" in ''|*[!0-9]*) err "COLD_RECLAIM_MIN_EVICTED_PERCENT doit être un entier"; exit 1;; esac
if [ "$COLD_RECLAIM_REQUEST_PERCENT" -lt 1 ] || [ "$COLD_RECLAIM_REQUEST_PERCENT" -gt 100 ]; then
  err "COLD_RECLAIM_REQUEST_PERCENT doit être dans [1;100] (reçu $COLD_RECLAIM_REQUEST_PERCENT)"; exit 1
fi
if [ "$COLD_RECLAIM_MIN_EVICTED_PERCENT" -lt 1 ] || [ "$COLD_RECLAIM_MIN_EVICTED_PERCENT" -gt 100 ]; then
  err "COLD_RECLAIM_MIN_EVICTED_PERCENT doit être dans [1;100] (reçu $COLD_RECLAIM_MIN_EVICTED_PERCENT)"; exit 1
fi
case "$COLD_AXIS_REQUIRED" in 0|1) ;; *) err "COLD_AXIS_REQUIRED doit valoir 0 ou 1"; exit 1;; esac
if [ "$SURCH_SOURCE_FETCH_PROFILE" = "1" ] && [ "$PROBE_REQUESTS" -ne 1000 ]; then
  err "protocole L2 profilé invalide : PROBE_REQUESTS doit rester 1000 (reçu $PROBE_REQUESTS)"
  exit 1
fi
case "$COLD_PROBE_REQUESTS" in ''|*[!0-9]*) err "COLD_PROBE_REQUESTS doit être un entier"; exit 1;; esac
if [ "$COLD_PROBE_REQUESTS" -ne 50 ]; then
  err "protocole L2 cold invalide : COLD_PROBE_REQUESTS doit rester 50 (reçu $COLD_PROBE_REQUESTS)"
  exit 1
fi
case "$(stat -fc %T "$OUT_DIR" 2>/dev/null)" in tmpfs)
  err "AVERTISSEMENT OUT_DIR=$OUT_DIR est sur tmpfs (=RAM hôte) — les gros artefacts (bulk.ndjson) pèseront sur la mémoire";;
esac

# ---- garde-fous ----
[ "$(stat -fc %T /sys/fs/cgroup 2>/dev/null)" = "cgroup2fs" ] || { err "cgroup v2 requis"; exit 1; }
gov="$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo '?')"
if [ "$gov" != "performance" ]; then
  # Sur une VM virtualisée, `cpufreq` n'est pas exposé du tout : la fréquence est
  # pilotée par l'hyperviseur et le gouverneur est INCONTRÔLABLE, pas mal réglé.
  # On distingue donc les deux cas : absence de cpufreq (accepté, tracé dans la
  # scorecard, le bruit résiduel étant identique pour A et B et compensé par les
  # paires contrebalancées) versus gouverneur présent mais non-performance (refusé,
  # car là on POURRAIT le corriger et ne pas le faire biaiserait la mesure).
  if [ "$P2_MEASURE" = "1" ] && [ "$gov" != "?" ]; then
    err "protocole P2 invalide : gouverneur=$gov, performance obligatoire (corrigible sur cette machine)"
    exit 1
  fi
  if [ "$P2_MEASURE" = "1" ]; then
    err "AVERTISSEMENT protocole P2 : cpufreq absent (VM) — fréquence non contrôlable, biais assumé et identique A/B"
  fi
  err "AVERTISSEMENT gouverneur=$gov (biais fréquence ; 'sudo cpupower frequency-set -g performance' pour un run rigoureux)"
fi

# ---- plafonnement ressources hôte (post-mortem 2026-07-11 : OOM global machine) ----
# La nuit du 10-11/07 un run 28M a contribué à un OOM GLOBAL de l'hôte (le noyau a tué des
# processus tiers). Failles côté harnais : conteneurs auxiliaires (feeder split/curl, sondes)
# SANS cap mémoire -> la page cache du split 14,7 Go n'était pas bornée ; partie hôte
# (awk corpus/sondes) non bornée ; OUT_DIR par défaut sur /tmp (tmpfs = RAM). Garde-fous,
# AVANT tout travail — un emballement doit tuer le RUN, jamais la machine :
#  (0) re-exec dans un scope systemd user plafonné (MemoryMax) : borne les process hôte du
#      harnais Y COMPRIS leur page cache de lecture corpus (comptée au scope en cgroup v2)
#  (1) verrou flock : un seul fair-ab à la fois
#  (2) préflight : refus de démarrer si MemAvailable < cap conteneur + cap scope + marge
#  (3) trap : teardown conteneurs/volumes/réseau même sur interruption (INT/TERM)
# Les conteneurs moteurs étaient déjà cappés (--memory) ; les auxiliaires le sont via $AUXCAP.
HARNESS_MEM_MAX="${HARNESS_MEM_MAX:-3G}"              # cap du scope hôte du harnais (suffixe MAJUSCULE : systemd)
PREFLIGHT_MARGIN_MIB="${PREFLIGHT_MARGIN_MIB:-2048}"  # marge exigée au-delà des deux caps
# 1 = passer outre le préflight (déconseillé) ; P2 le refuse plus haut.
PREFLIGHT_FORCE="${PREFLIGHT_FORCE:-0}"
AUX_MEM="${AUX_MEM:-512m}"                            # cap des conteneurs auxiliaires
AUXCAP="--memory=$AUX_MEM --memory-swap=$AUX_MEM"
# La sonde ne partage aucun cœur avec le moteur : son coût CPU reste ainsi
# mesurable séparément. On ne suppose pas une topologie SMT particulière ;
# l'ensemble complémentaire de CPUSET, borné par nproc, est la seule source.
HOST_CPU_COUNT=$(nproc)
case "$HOST_CPU_COUNT" in ''|*[!0-9]*|0) err "nproc invalide : $HOST_CPU_COUNT"; exit 1;; esac
[ -n "$CPUSET" ] || { err "CPUSET ne doit pas être vide"; exit 1; }
PROBE_CPUSET=$(awk -v n="$HOST_CPU_COUNT" -v selected="$CPUSET" '
  BEGIN {
    if (n < 2) exit 1
    count = split(selected, ranges, ",")
    for (i = 1; i <= count; i++) {
      if (ranges[i] ~ /^[0-9]+$/) {
        first = ranges[i]; last = ranges[i]
      } else if (ranges[i] ~ /^[0-9]+-[0-9]+$/) {
        split(ranges[i], bounds, "-"); first = bounds[1]; last = bounds[2]
      } else {
        exit 1
      }
      if (first < 0 || last < first || last >= n) exit 1
      for (cpu = first; cpu <= last; cpu++) used[cpu] = 1
    }
    for (cpu = 0; cpu < n; cpu++) {
      if (!(cpu in used)) out = out == "" ? cpu : out "," cpu
    }
    if (out == "") exit 1
    print out
  }
')
probe_cpuset_rc=$?
if [ "$probe_cpuset_rc" -ne 0 ] || [ -z "$PROBE_CPUSET" ]; then
  err "CPUSET invalide ou aucun cœur restant pour la sonde : CPUSET=$CPUSET, nproc=$HOST_CPU_COUNT"
  exit 1
fi
if [ "$P2_MEASURE" = "1" ]; then
  # L'ancienne exigence d'une b3-16 (nproc=4, CPUSET=0-2, sonde=3) était
  # erronée : le nombre total de cœurs n'influence pas une paire A/B quand
  # chaque moteur reçoit le même cpuset et que la sonde est isolée. Elle
  # rendait en outre P2 impossible avec ses caps mémoire fixes. Le cpuset
  # moteur est validé non vide ci-dessus ; PROBE_CPUSET est son complément
  # calculé et non vide, donc la sonde est forcément pinnée hors du moteur.
  # La configuration effectivement observée est inscrite dans chaque
  # scorecard et p2-report.sh refuse toute paire A/B qui ne l'apparie pas.
  for ((p2_cpu = 0; p2_cpu < HOST_CPU_COUNT; p2_cpu++)); do
    p2_cpu_gov=$(cat "/sys/devices/system/cpu/cpu${p2_cpu}/cpufreq/scaling_governor" 2>/dev/null || true)
    # Même distinction qu'au garde-fou global : cpufreq absent = VM (accepté),
    # gouverneur présent mais non-performance = corrigible donc refusé.
    [ -z "$p2_cpu_gov" ] || [ "$p2_cpu_gov" = "performance" ] || {
      err "protocole P2 invalide : gouverneur cpu$p2_cpu=$p2_cpu_gov, performance obligatoire (corrigible)"
      exit 1
    }
  done
  [ "$(mem_to_mib "$MEM_LIMIT")" -eq 6144 ] \
    && [ "$(mem_to_mib "$HARNESS_MEM_MAX")" -eq 3072 ] \
    && [ "$PREFLIGHT_MARGIN_MIB" -eq 2048 ] \
    && [ "$(mem_to_mib "$AUX_MEM")" -eq 512 ] || {
      err "protocole P2 invalide : caps attendus MEM_LIMIT=6g HARNESS_MEM_MAX=3G PREFLIGHT_MARGIN_MIB=2048 AUX_MEM=512m"
      exit 1
    }
  [ "$POSTINGS_DISK" = "1" ] \
    && [ "${SURCH_SOURCE_COMPRESS:-}" = "1" ] \
    && [ -z "${SURCH_SOURCE_FETCH_PARALLEL:-}" ] \
    && [ "$PROBE_FIELD_NOM" = "NOM" ] \
    && [ "$PROBE_FIELD_PRENOMS" = "PRENOMS" ] || {
      err "protocole P2 invalide : configuration postings/source différente du cahier des charges"
      exit 1
    }
  case "$P2_EXPECTED_DOCS:$P2_REQUIRED_SEGMENTS" in
    *[!0-9:]*|:*|*::*) err "paramètres P2 documents/segments invalides"; exit 1;;
  esac
  if [ "$P2_SEGMENT_GATE" = "exact" ]; then
    [ "$P2_PAIR_COUNT" -eq 1000 ] \
      && [ "${SURCH_FLUSH_BUDGET_BYTES:-}" = "268435456" ] \
      && [ "${SURCH_MERGE_FANIN:-}" = "8" ] \
      && [ "${SURCH_DENSIFY_BUDGET_DOCS:-}" = "1000000" ] \
      && [ "${SURCH_MERGE_MAX_DOCS:-}" = "7000000" ] || {
        err "P2 full invalide : budgets de segments différents du protocole"; exit 1;
      }
  elif [ "$P2_SEGMENT_GATE" = "minimum" ]; then
    [ "$P2_PAIR_COUNT" -eq 100 ] \
      && [ "${SURCH_FLUSH_BUDGET_BYTES:-}" = "33554432" ] \
      && [ "${SURCH_MERGE_FANIN:-}" = "64" ] || {
        err "P2 smoke invalide : budgets de segments différents du protocole"; exit 1;
      }
  else
    err "P2_SEGMENT_GATE doit valoir exact ou minimum"; exit 1
  fi
  case "$P2_CPU_STEAL_MAX_PERCENT" in ''|*[!0-9.]*|*.*.*) err "P2_CPU_STEAL_MAX_PERCENT invalide"; exit 1;; esac
fi
PROBE_AUXCAP="$AUXCAP --cpuset-cpus=$PROBE_CPUSET"
log "sonde CPUSET=$PROBE_CPUSET (moteur=$CPUSET, nproc=$HOST_CPU_COUNT)"
if [ "${FAIRAB_SCOPED:-0}" != "1" ] && command -v systemd-run >/dev/null 2>&1 \
   && systemd-run --user --scope -q -p MemoryMax=64M -- true >/dev/null 2>&1; then
  log "re-exec dans un scope systemd plafonné (MemoryMax=$HARNESS_MEM_MAX, swap scope 256M)"
  FAIRAB_SCOPED=1 exec systemd-run --user --scope -q \
    -p MemoryMax="$HARNESS_MEM_MAX" -p MemorySwapMax=256M -- "$0" "$@"
fi
[ "${FAIRAB_SCOPED:-0}" = "1" ] || err "AVERTISSEMENT scope systemd indisponible -> partie hôte du harnais NON plafonnée"
if [ "$P2_MEASURE" = "1" ] && [ "${FAIRAB_SCOPED:-0}" != "1" ]; then
  err "protocole P2 invalide : scope systemd MemoryMax indisponible"
  exit 1
fi
exec 9>"${XDG_RUNTIME_DIR:-/tmp}/fair-ab.lock"
flock -n 9 || { err "un autre fair-ab tourne déjà (verrou fair-ab.lock) — runs concurrents refusés"; exit 1; }
mem_avail_mib=$(awk '/^MemAvailable:/{print int($2/1024)}' /proc/meminfo)
need_mib=$(( $(mem_to_mib "$MEM_LIMIT") + $(mem_to_mib "$HARNESS_MEM_MAX") + PREFLIGHT_MARGIN_MIB ))
if [ "${mem_avail_mib:-0}" -lt "$need_mib" ]; then
  if [ "$PREFLIGHT_FORCE" = "1" ]; then
    err "AVERTISSEMENT préflight bypassé (PREFLIGHT_FORCE=1) : ${mem_avail_mib}MiB dispo < ${need_mib}MiB requis"
  else
    err "préflight mémoire : ${mem_avail_mib}MiB disponibles < ${need_mib}MiB requis (cap conteneur $(mem_to_mib "$MEM_LIMIT")MiB + scope harnais $(mem_to_mib "$HARNESS_MEM_MAX")MiB + marge ${PREFLIGHT_MARGIN_MIB}MiB) — libérer de la RAM ou PREFLIGHT_FORCE=1"
    exit 1
  fi
fi
swap_total_kib=$(awk '/^SwapTotal:/{print $2}' /proc/meminfo); swap_free_kib=$(awk '/^SwapFree:/{print $2}' /proc/meminfo)
[ "${swap_total_kib:-0}" -gt 0 ] && [ "${swap_free_kib:-0}" -lt $(( swap_total_kib / 10 )) ] \
  && err "AVERTISSEMENT swap hôte quasi plein ($(( (swap_total_kib - swap_free_kib) / 1024 ))/$(( swap_total_kib / 1024 ))MiB) : machine déjà sous pression mémoire"
# BULK_FILE fourni => on n'a plus besoin du corpus brut INSEE ; sinon il est requis
if [ -n "$BULK_FILE" ]; then
  [ -s "$BULK_FILE" ] || { err "BULK_FILE introuvable/vide : $BULK_FILE"; exit 1; }
  BULK_FILE="$(readlink -f "$BULK_FILE")"   # docker -v exige un chemin absolu
else
  [ -f "$DATA_FILE" ] || { err "corpus introuvable : $DATA_FILE"; exit 1; }
fi
if [ -n "$MAPPING_FILE" ]; then
  [ -s "$MAPPING_FILE" ] || { err "MAPPING_FILE introuvable/vide : $MAPPING_FILE"; exit 1; }
  MAPPING_FILE="$(readlink -f "$MAPPING_FILE")"
fi

# ---- 1. corpus : INSEE largeur fixe -> NDJSON bulk (mêmes docs pour les 2 moteurs) ----
# BULK_FILE fourni => on l'indexe TEL QUEL (bypass builder). Sinon on (re)construit depuis l'INSEE.
if [ -n "$BULK_FILE" ]; then
  BULK="$BULK_FILE"
  log "corpus fourni via BULK_FILE : $BULK (builder awk bypassé)"
else
  BULK="$OUT_DIR/bulk.ndjson"
  if [ ! -s "$BULK" ] || [ "$(( $(wc -l < "$BULK") / 2 ))" -ne "$CORPUS_LINES" ]; then
    log "construction du corpus ($CORPUS_LINES docs) depuis $DATA_FILE"
    head -n "$CORPUS_LINES" "$DATA_FILE" | awk '
    # esc() : neutralise ce qui casserait le JSON — backslash, guillemet et caractères
    # de contrôle sont RETIRÉS (le corpus INSEE en contient : ex. un "\D" -> escape JSON
    # invalide qui faisait rejeter tout le _bulk de 10k docs par Surch, silencieusement).
    function esc(x){ gsub(/[[:cntrl:]\\"]/,"",x); return x }
    {
    line=$0
    # INSEE deces largeur fixe : nom*prénoms/ (1-80), sexe(81), naissance AAAAMMJJ(82-89),
    # code lieu nais(90-94), libellé lieu nais(95-124), décès AAAAMMJJ(155-162)
    nomp=substr(line,1,80); sub(/ +$/,"",nomp)
    split(nomp, a, "[*/]"); nom=a[1]; prenoms=a[2]
    sexe=substr(line,81,1)
    dnais=substr(line,82,8)
    lieu=substr(line,95,30); sub(/ +$/,"",lieu)
    ddeces=substr(line,155,8)
    nom=esc(nom); prenoms=esc(prenoms); lieu=esc(lieu)
    printf "{\"index\":{\"_id\":\"%d\"}}\n", NR
    printf "{\"nom\":\"%s\",\"prenoms\":\"%s\",\"sexe\":\"%s\",\"date_naissance\":\"%s\",\"lieu_naissance\":\"%s\",\"date_deces\":\"%s\"}\n", nom, prenoms, sexe, dnais, lieu, ddeces
  }' > "$BULK"
  fi
fi
NDOCS=$(( $(wc -l < "$BULK") / 2 ))
log "corpus prêt : $NDOCS docs ($(du -h "$BULK" | cut -f1))"

# ---- P2 : entrées gelées, strictement éligibles au chemin bool.must disque ----
# Les analyseurs découpent les blancs, apostrophes et ponctuation. La clé de
# sélection est la même chaîne que le mapping : asciifolding latin puis
# lowercase. Une forme brute non ASCII est donc admise si, et seulement si,
# son terme analysé est mono-token ASCII alphanumérique.
p2_sha256(){ sha256sum "$1" | awk '{print $1}'; }

p2_validate_pairs(){
  local pairs="$1"
  local wanted="$2"
  awk -f "$P2_ASCIIFOLD_AWK" -f <(printf '%s\n' '
    NF != 3 || $1 != NR || p2_analysed_nom($2) !~ /^[a-z0-9]+$/ || p2_analysed_nom($3) !~ /^[a-z0-9]+$/ \
      || p2_analysed_nom($2) == p2_analysed_nom(fixed) || (p2_analysed_nom($2) in seen) { invalid = 1; exit }
    { seen[p2_analysed_nom($2)] = 1 }
    END { exit (invalid || NR != wanted) }
  ') -F '\t' -v wanted="$wanted" -v fixed="$PROBE_FIXED_TERM" "$pairs"
}

p2_validate_control_names(){
  local names="$1"
  local wanted="$2"
  awk -f "$P2_ASCIIFOLD_AWK" -f <(printf '%s\n' '
    NF != 2 || $1 != NR || p2_analysed_nom($2) !~ /^[a-z0-9]+$/ \
      || p2_analysed_nom($2) == p2_analysed_nom(fixed) || (p2_analysed_nom($2) in seen) { invalid = 1; exit }
    { seen[p2_analysed_nom($2)] = 1 }
    END { exit (invalid || NR != wanted) }
  ') -F '\t' -v wanted="$wanted" -v fixed="$PROBE_FIXED_TERM" "$names"
}

# Les trois ensembles sont des ensembles de NOM, pas seulement des lignes de
# corpus différentes. Cette vérification est délibérément distincte de la
# sélection : une intersection est une invalidité de protocole, jamais une
# occasion de retomber sur les corps historiques.
p2_validate_term_sets(){
  local bool_pairs="$1"
  local control_names="$2"
  local warm_pairs="$3"
  p2_validate_pairs "$bool_pairs" "$P2_PAIR_COUNT" \
    && p2_validate_control_names "$control_names" "$P2_PAIR_COUNT" \
    && p2_validate_pairs "$warm_pairs" "$P2_WARM_TERM_COUNT" || return 1
  awk -f "$P2_ASCIIFOLD_AWK" -f <(printf '%s\n' '
    FILENAME == bool_pairs { bool[p2_analysed_nom($2)] = 1; next }
    FILENAME == control_names {
      term = p2_analysed_nom($2)
      if ((term in bool) || (term in control)) { invalid = 1; exit }
      control[term] = 1; next
    }
    FILENAME == warm_pairs {
      term = p2_analysed_nom($2)
      if ((term in bool) || (term in control) || (term in warm)) { invalid = 1; exit }
      warm[term] = 1
    }
    END { exit invalid }
  ') -F '\t' -v bool_pairs="$bool_pairs" -v control_names="$control_names" -v warm_pairs="$warm_pairs" "$bool_pairs" "$control_names" "$warm_pairs"
}

p2_validate_body_files(){
  local bool_pairs="$1"
  local control_names="$2"
  local warm_pairs="$3"
  local bool10="$4"
  local bool0="$5"
  local control10="$6"
  local warm="$7"
  local fixed="$8"
  local replay="${9:-}"
  local -a awk_inputs=("$bool_pairs" "$control_names" "$warm_pairs" "$bool10" "$bool0" "$control10" "$warm")
  local expected_bool="$P2_PAIR_COUNT"
  local expected_warm="$P2_WARM_TERM_COUNT"
  [ "$(wc -l < "$bool10" 2>/dev/null || echo 0)" -eq "$expected_bool" ] \
    && [ "$(wc -l < "$bool0" 2>/dev/null || echo 0)" -eq "$expected_bool" ] \
    && [ "$(wc -l < "$control10" 2>/dev/null || echo 0)" -eq "$expected_bool" ] \
    && [ "$(wc -l < "$warm" 2>/dev/null || echo 0)" -eq $(( 2 * expected_warm )) ] \
    && [ "$(wc -l < "$fixed" 2>/dev/null || echo 0)" -eq "$expected_bool" ] || return 1
  if [ "$P2_REPLAY_MIX_5050" = "1" ]; then
    [ -n "$replay" ] && [ "$(wc -l < "$replay" 2>/dev/null || echo 0)" -eq $(( 2 * expected_bool )) ] || return 1
    awk_inputs+=("$replay")
  fi
  awk -v bool_pairs="$bool_pairs" -v control_names="$control_names" -v warm_pairs="$warm_pairs" \
      -v bool10="$bool10" -v bool0="$bool0" -v control10="$control10" -v warm="$warm" -v replay="$replay" \
      -v fnom="$PROBE_FIELD_NOM" -v fpre="$PROBE_FIELD_PRENOMS" -v wanted="$expected_bool" -v warm_wanted="$expected_warm" \
      -v replay_enabled="$P2_REPLAY_MIX_5050" '
    function bool_body(nom, pre, size) {
      return "{\"query\":{\"bool\":{\"must\":[{\"match\":{\"" fnom "\":\"" nom "\"}},{\"match\":{\"" fpre "\":\"" pre "\"}}]}},\"size\":" size "}"
    }
    function match_body(nom, size) {
      return "{\"query\":{\"match\":{\"" fnom "\":\"" nom "\"}},\"size\":" size "}"
    }
    FILENAME == bool_pairs { bool_nom[++bool_count] = $2; bool_pre[bool_count] = $3; next }
    FILENAME == control_names { control_nom[++control_count] = $2; next }
    FILENAME == warm_pairs { warm_nom[++warm_count] = $2; warm_pre[warm_count] = $3; next }
    FILENAME == bool10 {
      ++bool10_count
      if ($0 != bool_body(bool_nom[bool10_count], bool_pre[bool10_count], 10)) invalid = 1
      next
    }
    FILENAME == bool0 {
      ++bool0_count
      if ($0 != bool_body(bool_nom[bool0_count], bool_pre[bool0_count], 0)) invalid = 1
      next
    }
    FILENAME == control10 {
      ++control10_count
      if ($0 != match_body(control_nom[control10_count], 10)) invalid = 1
      next
    }
    FILENAME == warm {
      ++warm_body_count
      if (warm_body_count <= warm_wanted) {
        if ($0 != match_body(warm_nom[warm_body_count], 10)) invalid = 1
      } else {
        warm_index = warm_body_count - warm_wanted
        if ($0 != bool_body(warm_nom[warm_index], warm_pre[warm_index], 10)) invalid = 1
      }
      next
    }
    FILENAME == replay {
      ++replay_count
      replay_index = int((replay_count + 1) / 2)
      if (replay_count % 2 == 1) {
        if ($0 != bool_body(bool_nom[replay_index], bool_pre[replay_index], 10)) invalid = 1
      } else if ($0 != match_body(bool_nom[replay_index], 10)) invalid = 1
      next
    }
    END {
      if (bool_count != wanted || control_count != wanted || warm_count != warm_wanted \
          || bool10_count != wanted || bool0_count != wanted || control10_count != wanted \
          || warm_body_count != 2 * warm_wanted || (replay_enabled == "1" && replay_count != 2 * wanted)) invalid = 1
      exit invalid
    }
  ' "${awk_inputs[@]}" || return 1
  awk -v n="$expected_bool" -v fnom="$PROBE_FIELD_NOM" -v term="$PROBE_FIXED_TERM" '
    { expected = "{\"query\":{\"match\":{\"" fnom "\":\"" term "\"}},\"size\":10}"; if ($0 != expected) { invalid = 1; exit } }
    END { exit (invalid || NR != n) }
  ' "$fixed"
}

p2_manifest_value(){
  local key="$1"
  local file="$2"
  sed -n "s/^${key}=//p" "$file" | tail -n 1
}

p2_validate_frozen_inputs(){
  local manifest="$1"
  local expected
  local actual
  local key
  local file
  [ "$(p2_manifest_value protocol "$manifest")" = "$P2_PROTOCOL_VERSION" ] || return 1
  [ "$(p2_manifest_value replay_mix_5050 "$manifest")" = "$P2_REPLAY_MIX_5050" ] || return 1
  for key_file in \
    "bulk_sha256:$BULK" \
    "mapping_sha256:$MAPPING_FILE" \
    "bool_pairs_sha256:$P2_BOOL_PAIRS" \
    "match_control_names_sha256:$P2_MATCH_CONTROL_NAMES" \
    "warm_pairs_sha256:$P2_WARM_PAIRS" \
    "bool_size10_bodies_sha256:$P2_BOOL_SIZE10_BODIES" \
    "bool_size0_bodies_sha256:$P2_BOOL_SIZE0_BODIES" \
    "match_control_size10_bodies_sha256:$P2_MATCH_CONTROL_SIZE10_BODIES" \
    "warm_bodies_sha256:$P2_WARM_BODIES" \
    "fixed_bodies_sha256:$PROBE_FIXED_BODIES"; do
    key=${key_file%%:*}; file=${key_file#*:}
    expected=$(p2_manifest_value "$key" "$manifest")
    actual=$(p2_sha256 "$file" 2>/dev/null) || return 1
    [ -n "$expected" ] && [ "$expected" = "$actual" ] || return 1
  done
  if [ "$P2_REPLAY_MIX_5050" = "1" ]; then
    expected=$(p2_manifest_value replay_mix_5050_bodies_sha256 "$manifest")
    actual=$(p2_sha256 "$P2_REPLAY_MIX_5050_BODIES" 2>/dev/null) || return 1
    [ -n "$expected" ] && [ "$expected" = "$actual" ] || return 1
  fi
  expected=$(cat "$manifest.sha256" 2>/dev/null | awk '{print $1}')
  actual=$(p2_sha256 "$manifest" 2>/dev/null) || return 1
  [ -n "$expected" ] && [ "$expected" = "$actual" ] || return 1
  p2_validate_term_sets "$P2_BOOL_PAIRS" "$P2_MATCH_CONTROL_NAMES" "$P2_WARM_PAIRS" \
    && p2_validate_body_files "$P2_BOOL_PAIRS" "$P2_MATCH_CONTROL_NAMES" "$P2_WARM_PAIRS" \
      "$P2_BOOL_SIZE10_BODIES" "$P2_BOOL_SIZE0_BODIES" "$P2_MATCH_CONTROL_SIZE10_BODIES" \
      "$P2_WARM_BODIES" "$PROBE_FIXED_BODIES" "$P2_REPLAY_MIX_5050_BODIES"
}

p2_prepare_inputs(){
  local manifest
  local bool_tmp
  local control_tmp
  local warm_tmp
  local fixed_tmp
  local replay_tmp
  P2_BOOL_PAIRS="$P2_INPUT_DIR/probe_p2_bool_pairs.tsv"
  P2_MATCH_CONTROL_NAMES="$P2_INPUT_DIR/probe_p2_match_control_names.tsv"
  P2_WARM_PAIRS="$P2_INPUT_DIR/probe_p2_warm_pairs.tsv"
  P2_BOOL_SIZE10_BODIES="$P2_INPUT_DIR/probe_p2_bool_size10_bodies.ndjson"
  P2_BOOL_SIZE0_BODIES="$P2_INPUT_DIR/probe_p2_bool_size0_bodies.ndjson"
  P2_MATCH_CONTROL_SIZE10_BODIES="$P2_INPUT_DIR/probe_p2_match_control_size10_bodies.ndjson"
  P2_WARM_BODIES="$P2_INPUT_DIR/probe_p2_warm_bodies.ndjson"
  PROBE_FIXED_BODIES="$P2_INPUT_DIR/probe_p2_fixed_bodies.ndjson"
  P2_REPLAY_MIX_5050_BODIES="$P2_INPUT_DIR/probe_p2_replay_mix_5050_bodies.ndjson"
  # Les chemins génériques L2 réutilisent ces variables ; P2 les fixe sur les
  # formes bool explicites, sans jamais les employer pour le témoin autonome.
  PROBE_BODIES="$P2_BOOL_SIZE10_BODIES"
  PROBE_CONTROL_BODIES="$P2_BOOL_SIZE0_BODIES"
  PROBE_MANIFEST="$P2_INPUT_DIR/probe_p2_inputs.manifest"
  manifest="$PROBE_MANIFEST"
  P2_INPUT_MANIFEST_SHA_FILE="$manifest.sha256"
  mkdir -p "$P2_INPUT_DIR" || return 1

  if [ -s "$manifest" ]; then
    if ! p2_validate_frozen_inputs "$manifest"; then
      err "P2 : entrées gelées invalides ou différentes dans $P2_INPUT_DIR (régénération interdite)"
      return 1
    fi
    P2_INPUT_MANIFEST_SHA256=$(awk '{print $1}' "$P2_INPUT_MANIFEST_SHA_FILE")
    log "P2 : entrées gelées vérifiées (manifeste SHA-256=$P2_INPUT_MANIFEST_SHA256)"
    return 0
  fi
  if [ -n "$(find "$P2_INPUT_DIR" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]; then
    err "P2 : $P2_INPUT_DIR contient déjà des fichiers sans manifeste, écrasement refusé"
    return 1
  fi
  printf '%s' "$PROBE_FIXED_TERM" | awk '/^[A-Za-z0-9]+$/ { ok = 1 } END { exit !ok }' || {
    err "P2 : PROBE_FIXED_TERM doit être mono-token ASCII"; return 1;
  }

  log "P2 : sélection déterministe de $P2_PAIR_COUNT bool, $P2_PAIR_COUNT témoins et $P2_WARM_TERM_COUNT termes de chauffe mono-token"
  bool_tmp="$P2_BOOL_PAIRS.tmp"; control_tmp="$P2_MATCH_CONTROL_NAMES.tmp"; warm_tmp="$P2_WARM_PAIRS.tmp"
  if ! awk -v ndocs="$NDOCS" -v bool_wanted="$P2_PAIR_COUNT" -v control_wanted="$P2_PAIR_COUNT" \
      -v warm_wanted="$P2_WARM_TERM_COUNT" -v fnom="$PROBE_FIELD_NOM" -v fpre="$PROBE_FIELD_PRENOMS" \
      -v fixed="$PROBE_FIXED_TERM" -v bool_out="$bool_tmp" -v control_out="$control_tmp" -v warm_out="$warm_tmp" '
    function extract(line, key,    pat, val) {
      pat = "\"" key "\":\"[^\"]*\""
      if (!match(line, pat)) return ""
      val = substr(line, RSTART, RLENGTH)
      sub(/^"[^"]*":"/, "", val); sub(/"$/, "", val)
      return val
    }
    # Même table que les validateurs indépendants ci-dessus. Le mapping de
    # Surch applique asciifolding puis lowercase : cette clé, et non la forme
    # brute, décide de la disjonction des postings.
    function asciifold(value) {
      # ĸ et ſ survivent au NFD du moteur : les rendre non mono-token ici
      # préserve exactement leur exclusion sans les rabattre sur k ou s.
      gsub(/ĸ|ſ/, "!", value)
      gsub(/À|Á|Â|Ã|Ä|Å|Ā|Ă|Ą/, "A", value); gsub(/à|á|â|ã|ä|å|ā|ă|ą/, "a", value); gsub(/Æ/, "AE", value); gsub(/æ/, "ae", value); gsub(/Ç|Ć|Ĉ|Ċ|Č/, "C", value); gsub(/ç|ć|ĉ|ċ|č/, "c", value); gsub(/Ð|Ď|Đ/, "D", value); gsub(/ð|ď|đ/, "d", value); gsub(/È|É|Ê|Ë|Ē|Ĕ|Ė|Ę|Ě/, "E", value); gsub(/è|é|ê|ë|ē|ĕ|ė|ę|ě/, "e", value); gsub(/Ĝ|Ğ|Ġ|Ģ/, "G", value); gsub(/ĝ|ğ|ġ|ģ/, "g", value); gsub(/Ĥ|Ħ/, "H", value); gsub(/ĥ|ħ/, "h", value); gsub(/Ì|Í|Î|Ï|Ĩ|Ī|Ĭ|Į|İ/, "I", value); gsub(/ì|í|î|ï|ĩ|ī|ĭ|į|ı/, "i", value); gsub(/Ĳ/, "IJ", value); gsub(/ĳ/, "ij", value); gsub(/Ĵ/, "J", value); gsub(/ĵ/, "j", value); gsub(/Ķ/, "K", value); gsub(/ķ|ĸ/, "k", value); gsub(/Ĺ|Ļ|Ľ|Ŀ|Ł/, "L", value); gsub(/ĺ|ļ|ľ|ŀ|ł/, "l", value); gsub(/Ñ|Ń|Ņ|Ň|Ŋ/, "N", value); gsub(/ñ|ń|ņ|ň|ŋ/, "n", value); gsub(/Ò|Ó|Ô|Õ|Ö|Ø|Ō|Ŏ|Ő/, "O", value); gsub(/ò|ó|ô|õ|ö|ø|ō|ŏ|ő/, "o", value); gsub(/Œ/, "OE", value); gsub(/œ/, "oe", value); gsub(/Ŕ|Ŗ|Ř/, "R", value); gsub(/ŕ|ŗ|ř/, "r", value); gsub(/Ś|Ŝ|Ş|Š/, "S", value); gsub(/ś|ŝ|ş|š|ſ/, "s", value); gsub(/ß/, "ss", value); gsub(/Ţ|Ť|Ŧ/, "T", value); gsub(/Þ/, "TH", value); gsub(/ţ|ť|ŧ/, "t", value); gsub(/þ/, "th", value); gsub(/Ù|Ú|Û|Ü|Ũ|Ū|Ŭ|Ů|Ű|Ų/, "U", value); gsub(/ù|ú|û|ü|ũ|ū|ŭ|ů|ű|ų/, "u", value); gsub(/Ŵ/, "W", value); gsub(/ŵ/, "w", value); gsub(/Ý|Ÿ|Ŷ/, "Y", value); gsub(/ý|ÿ|ŷ/, "y", value); gsub(/Ź|Ż|Ž/, "Z", value); gsub(/ź|ż|ž/, "z", value); return value
    }
    function mono(value) { return value ~ /^[a-z0-9]+$/ }
    function analysed_nom(value) { return tolower(asciifold(value)) }
    function pre_eligible(value) { return mono(analysed_nom(value)) }
    function target_for_bucket(kind) {
      # Ordonnancement pondéré déterministe : la plus petite fraction déjà
      # attribuée reçoit le bucket suivant. Il respecte exactement les tailles
      # demandées, y compris le smoke 100/100/200, tout en répartissant les
      # trois ensembles sur tout le corpus sans shuffle.
      kind = "bool"
      if (scheduled_bool >= bool_wanted || (scheduled_control < control_wanted && scheduled_control * bool_wanted < scheduled_bool * control_wanted)) kind = "control"
      if (kind == "bool") {
        if (scheduled_warm < warm_wanted && (scheduled_bool >= bool_wanted || scheduled_warm * bool_wanted < scheduled_bool * warm_wanted)) kind = "warm"
      } else if (scheduled_warm < warm_wanted && (scheduled_control >= control_wanted || scheduled_warm * control_wanted < scheduled_control * warm_wanted)) kind = "warm"
      if (kind == "bool") scheduled_bool++
      else if (kind == "control") scheduled_control++
      else scheduled_warm++
      return kind
    }
    function take(kind, nom, pre) {
      used[analysed_nom(nom)] = 1
      if (kind == "bool") { bool_nom[++bool_count] = nom; bool_pre[bool_count] = pre }
      else if (kind == "control") control_nom[++control_count] = nom
      else { warm_nom[++warm_count] = nom; warm_pre[warm_count] = pre }
    }
    NR % 2 == 0 {
      doc++
      nom = extract($0, fnom); pre = extract($0, fpre)
      term = analysed_nom(nom)
      if (!mono(term) || term == analysed_nom(fixed)) next
      bucket = int((doc - 1) * (bool_wanted + control_wanted + warm_wanted) / ndocs) + 1
      if (bucket >= 1 && bucket <= bool_wanted + control_wanted + warm_wanted \
          && bucket_count[bucket] < 32 && !((bucket SUBSEP term) in bucket_seen)) {
        bucket_seen[bucket, term] = 1
        bucket_nom[bucket, ++bucket_count[bucket]] = nom
        bucket_pre[bucket, bucket_count[bucket]] = pre
      }
      if (fallback_count < (bool_wanted + control_wanted + warm_wanted) * 32 && !(term in fallback_seen)) {
        fallback_seen[term] = 1
        fallback_nom[++fallback_count] = nom; fallback_pre[fallback_count] = pre
      }
    }
    END {
      total = bool_wanted + control_wanted + warm_wanted
      for (bucket = 1; bucket <= total; bucket++) {
        kind = target_for_bucket(bucket)
        for (candidate = 1; candidate <= bucket_count[bucket]; candidate++) {
          nom = bucket_nom[bucket, candidate]
          if (!(analysed_nom(nom) in used) && (kind == "control" || pre_eligible(bucket_pre[bucket, candidate]))) { take(kind, nom, bucket_pre[bucket, candidate]); break }
        }
      }
      for (i = 1; i <= fallback_count; i++) {
        nom = fallback_nom[i]
        if (analysed_nom(nom) in used) continue
        if (bool_count < bool_wanted && pre_eligible(fallback_pre[i])) take("bool", nom, fallback_pre[i])
        else if (control_count < control_wanted) take("control", nom, fallback_pre[i])
        else if (warm_count < warm_wanted && pre_eligible(fallback_pre[i])) take("warm", nom, fallback_pre[i])
      }
      if (bool_count != bool_wanted || control_count != control_wanted || warm_count != warm_wanted) exit 1
      for (i = 1; i <= bool_wanted; i++) print i "\t" bool_nom[i] "\t" bool_pre[i] > bool_out
      for (i = 1; i <= control_wanted; i++) print i "\t" control_nom[i] > control_out
      for (i = 1; i <= warm_wanted; i++) print i "\t" warm_nom[i] "\t" warm_pre[i] > warm_out
    }
  ' "$BULK"; then
    rm -f "$bool_tmp" "$control_tmp" "$warm_tmp"
    err "P2 : moins de termes mono-token uniques/disjoints pour les ensembles bool, témoin et chauffe"
    return 1
  fi
  if ! p2_validate_term_sets "$bool_tmp" "$control_tmp" "$warm_tmp"; then
    rm -f "$bool_tmp" "$control_tmp" "$warm_tmp"
    err "P2 : ensembles de termes non mono-token, incomplets ou non disjoints sur NOM"
    return 1
  fi
  mv "$bool_tmp" "$P2_BOOL_PAIRS" && mv "$control_tmp" "$P2_MATCH_CONTROL_NAMES" && mv "$warm_tmp" "$P2_WARM_PAIRS" || return 1

  if ! awk -F '\t' -v bool_pairs="$P2_BOOL_PAIRS" -v control_names="$P2_MATCH_CONTROL_NAMES" -v warm_pairs="$P2_WARM_PAIRS" \
      -v bool10="$P2_BOOL_SIZE10_BODIES" -v bool0="$P2_BOOL_SIZE0_BODIES" \
      -v control10="$P2_MATCH_CONTROL_SIZE10_BODIES" -v warm="$P2_WARM_BODIES" -v replay="$P2_REPLAY_MIX_5050_BODIES" \
      -v fnom="$PROBE_FIELD_NOM" -v fpre="$PROBE_FIELD_PRENOMS" \
      -v replay_enabled="$P2_REPLAY_MIX_5050" '
    function bool_body(nom, pre, size) {
      return "{\"query\":{\"bool\":{\"must\":[{\"match\":{\"" fnom "\":\"" nom "\"}},{\"match\":{\"" fpre "\":\"" pre "\"}}]}},\"size\":" size "}"
    }
    function match_body(nom, size) {
      return "{\"query\":{\"match\":{\"" fnom "\":\"" nom "\"}},\"size\":" size "}"
    }
    FILENAME == bool_pairs {
      print bool_body($2, $3, 10) >> bool10
      print bool_body($2, $3, 0) >> bool0
      if (replay_enabled == "1") { print bool_body($2, $3, 10) >> replay; print match_body($2, 10) >> replay }
      next
    }
    FILENAME == control_names { print match_body($2, 10) >> control10; next }
    FILENAME == warm_pairs {
      # Un fichier gelé unique : les 200 match, puis les 200 bool. Les deux
      # moitiés sont extraites sans les mélanger avant leur phase dédiée.
      print match_body($2, 10) >> warm
      warm_nom[++warm_count] = $2; warm_pre[warm_count] = $3
      next
    }
    END {
      for (i = 1; i <= warm_count; i++) print bool_body(warm_nom[i], warm_pre[i], 10) >> warm
    }
  ' "$P2_BOOL_PAIRS" "$P2_MATCH_CONTROL_NAMES" "$P2_WARM_PAIRS"; then
    err "P2 : génération des corps bool/témoin/chauffe impossible"
    return 1
  fi
  if ! awk -v n="$P2_PAIR_COUNT" -v fnom="$PROBE_FIELD_NOM" -v term="$PROBE_FIXED_TERM" '
    BEGIN { for (i = 1; i <= n; i++) print "{\"query\":{\"match\":{\"" fnom "\":\"" term "\"}},\"size\":10}" }
  ' > "$PROBE_FIXED_BODIES"; then
    err "P2 : génération des $P2_PAIR_COUNT témoins fixes MARTIN impossible"
    return 1
  fi
  if ! p2_validate_body_files "$P2_BOOL_PAIRS" "$P2_MATCH_CONTROL_NAMES" "$P2_WARM_PAIRS" \
      "$P2_BOOL_SIZE10_BODIES" "$P2_BOOL_SIZE0_BODIES" "$P2_MATCH_CONTROL_SIZE10_BODIES" \
      "$P2_WARM_BODIES" "$PROBE_FIXED_BODIES" "$P2_REPLAY_MIX_5050_BODIES"; then
    err "P2 : corps générés invalides"
    return 1
  fi
  {
    printf 'protocol=%s\n' "$P2_PROTOCOL_VERSION"
    printf 'replay_mix_5050=%s\n' "$P2_REPLAY_MIX_5050"
    printf 'bulk_sha256=%s\n' "$(p2_sha256 "$BULK")"
    printf 'mapping_sha256=%s\n' "$(p2_sha256 "$MAPPING_FILE")"
    printf 'bool_pairs_sha256=%s\n' "$(p2_sha256 "$P2_BOOL_PAIRS")"
    printf 'match_control_names_sha256=%s\n' "$(p2_sha256 "$P2_MATCH_CONTROL_NAMES")"
    printf 'warm_pairs_sha256=%s\n' "$(p2_sha256 "$P2_WARM_PAIRS")"
    printf 'bool_size10_bodies_sha256=%s\n' "$(p2_sha256 "$P2_BOOL_SIZE10_BODIES")"
    printf 'bool_size0_bodies_sha256=%s\n' "$(p2_sha256 "$P2_BOOL_SIZE0_BODIES")"
    printf 'match_control_size10_bodies_sha256=%s\n' "$(p2_sha256 "$P2_MATCH_CONTROL_SIZE10_BODIES")"
    printf 'warm_bodies_sha256=%s\n' "$(p2_sha256 "$P2_WARM_BODIES")"
    printf 'fixed_bodies_sha256=%s\n' "$(p2_sha256 "$PROBE_FIXED_BODIES")"
    if [ "$P2_REPLAY_MIX_5050" = "1" ]; then
      printf 'replay_mix_5050_bodies_sha256=%s\n' "$(p2_sha256 "$P2_REPLAY_MIX_5050_BODIES")"
    fi
  } > "$manifest" || return 1
  p2_sha256 "$manifest" > "$P2_INPUT_MANIFEST_SHA_FILE" || return 1
  P2_INPUT_MANIFEST_SHA256=$(cat "$P2_INPUT_MANIFEST_SHA_FILE")
  log "P2 : entrées créées puis gelées (manifeste SHA-256=$P2_INPUT_MANIFEST_SHA256)"
}

# ---- manifeste L2 : invalider les sondes si corpus ou contrat changent ----
# Le nombre de lignes seul ne prouve pas que les bodies correspondent encore
# au mapping courant. Le manifeste capture l'identité stat du corpus (sans le
# relire intégralement), le mapping et tous les paramètres qui influencent les
# requêtes; les quatre fichiers dérivés sont régénérés ensemble si nécessaire.
if [ "$P2_MEASURE" = "1" ]; then
  [ "$NDOCS" -eq "$P2_EXPECTED_DOCS" ] || {
    err "P2 : count corpus $NDOCS différent du count attendu $P2_EXPECTED_DOCS"; exit 1;
  }
  p2_prepare_inputs || { err "P2 : préparation des entrées échouée"; exit 1; }
else
PROBE_PROTOCOL_VERSION="l2-source-fetch-v3"
PROBE_NAMES="$OUT_DIR/probe_names.tsv"
PROBE_IDX="$OUT_DIR/probe_idx.txt"
PROBE_BODIES="$OUT_DIR/probe_rand_bodies.ndjson"
PROBE_FIXED_BODIES="$OUT_DIR/probe_fixed_bodies.ndjson"
PROBE_CONTROL_BODIES="$OUT_DIR/probe_no_source_bodies.ndjson"
PROBE_MANIFEST="$OUT_DIR/probe_manifest.txt"
want_probe_n=$NDOCS; [ "$want_probe_n" -gt "$PROBE_NAMES_N" ] && want_probe_n=$PROBE_NAMES_N
probe_corpus_identity=$(stat -Lc '%d:%i:%s:%Y' "$BULK" 2>/dev/null) || {
  err "fingerprint corpus impossible : $BULK"; exit 1;
}
if [ -n "$MAPPING_FILE" ]; then
  probe_mapping_identity=$(stat -Lc '%d:%i:%s:%Y' "$MAPPING_FILE" 2>/dev/null) || {
    err "fingerprint mapping impossible : $MAPPING_FILE"; exit 1;
  }
else
  probe_mapping_identity="mapping-minimal-interne"
fi
PROBE_MANIFEST_PAYLOAD=$(printf '%s\n' \
  "protocol=$PROBE_PROTOCOL_VERSION" \
  "corpus_path=$BULK" \
  "corpus_identity=$probe_corpus_identity" \
  "corpus_docs=$NDOCS" \
  "mapping_identity=$probe_mapping_identity" \
  "probe_field_nom=$PROBE_FIELD_NOM" \
  "probe_field_prenoms=$PROBE_FIELD_PRENOMS" \
  "probe_fixed_term=$PROBE_FIXED_TERM" \
  "probe_requests=$PROBE_REQUESTS" \
  "probe_names_n=$PROBE_NAMES_N" \
  "probe_names_wanted=$want_probe_n" \
  "request_cache=false")
PROBE_FINGERPRINT=$(printf '%s\n' "$PROBE_MANIFEST_PAYLOAD" | cksum | awk '{print $1 ":" $2}')
PROBE_CACHE_STALE=0
if [ ! -s "$PROBE_MANIFEST" ] \
   || [ "$(sed -n 's/^fingerprint=//p' "$PROBE_MANIFEST" 2>/dev/null | tail -1)" != "$PROBE_FINGERPRINT" ]; then
  PROBE_CACHE_STALE=1
  log "manifeste de sondes stale/absent : régénération complète (fingerprint=$PROBE_FINGERPRINT)"
fi

# ---- 1a. probe_names.tsv : échantillon déterministe tiré du corpus $BULK ----
# JAMAIS shuf sans graine, JAMAIS $RANDOM : échantillonnage À PAS FIXE (1 doc toutes les
# NDOCS/PROBE_NAMES_N lignes-doc). Comme on échantillonne le corpus BRUT (pas une liste de noms
# uniques), c'est un tirage PONDÉRÉ PAR LA FRÉQUENCE -> distribution Zipf naturelle (MARTIN sort
# proportionnellement à sa fréquence dans le corpus) : exactement le trafic matchID réel, sans
# inventer de distribution. Généré UNE FOIS avant la boucle ENGINES -> fichier partagé, identique
# pour ES et surch.
if [ "$PROBE_CACHE_STALE" = "1" ] || [ ! -s "$PROBE_NAMES" ] || [ "$(wc -l < "$PROBE_NAMES")" -ne "$want_probe_n" ]; then
  log "génération probe_names.tsv ($want_probe_n paires, pas fixe depuis \$BULK, champs $PROBE_FIELD_NOM/$PROBE_FIELD_PRENOMS)"
  awk -v ndocs="$NDOCS" -v n="$PROBE_NAMES_N" -v fnom="$PROBE_FIELD_NOM" -v fpre="$PROBE_FIELD_PRENOMS" '
    function esc(x){ gsub(/[[:cntrl:]\\"]/,"",x); return x }
    function extract(line, key,    pat, val) {
      pat = "\"" key "\":\"[^\"]*\""
      if (match(line, pat)) {
        val = substr(line, RSTART, RLENGTH)
        sub(/^"[^"]*":"/, "", val)
        sub(/"$/, "", val)
        return esc(val)
      }
      return ""
    }
    BEGIN { stride = ndocs / n; if (stride < 1) stride = 1; nextd = 1; d = 0; got = 0 }
    NR % 2 == 0 {
      d++
      if (got < n && d >= nextd) {
        print extract($0, fnom) "\t" extract($0, fpre)
        got++
        nextd += stride
      }
    }
  ' "$BULK" > "$PROBE_NAMES" || { err "échec génération probe_names.tsv"; exit 1; }
fi
PROBE_NAMES_COUNT=$(wc -l < "$PROBE_NAMES" 2>/dev/null); PROBE_NAMES_COUNT=${PROBE_NAMES_COUNT:-0}
[ "$PROBE_NAMES_COUNT" -eq "$want_probe_n" ] || {
  err "probe_names.tsv invalide : $PROBE_NAMES_COUNT/$want_probe_n lignes"; exit 1;
}
log "probe_names.tsv prêt : $PROBE_NAMES_COUNT paires nom/prenoms"

# ---- 1b (préparation) : requêtes random pré-générées, IDENTIQUES pour les 2 moteurs ----
# Séquence d'indices déterministe dans probe_names.tsv (LCG à graine fixe -> reproductible,
# jamais $RANDOM/shuf) ; mix 50/50 match/bool décidé par la parité de l'itération. Le LCG ne
# choisit que le nom : sa précision flottante awk ne peut donc plus biaiser le mix. size:10
# OBLIGATOIRE (force le fetch _source, le poste
# page-cache le plus gros — cf brainstorm-4-fronts-2026-07-09.md P2). Un seul fichier de bodies
# généré ICI (pas par moteur) -> même fichier monté dans les 2 conteneurs = mêmes requêtes, même
# ordre, par construction (pas seulement "en principe").
if [ "$PROBE_CACHE_STALE" = "1" ] || [ ! -s "$PROBE_BODIES" ] || [ "$(wc -l < "$PROBE_BODIES")" -ne "$PROBE_REQUESTS" ]; then
  log "génération séquence random ($PROBE_REQUESTS requêtes, LCG graine fixe, fichier partagé ES/surch)"
  awk -v n="$PROBE_REQUESTS" -v maxidx="$PROBE_NAMES_COUNT" -v fnom="$PROBE_FIELD_NOM" -v fpre="$PROBE_FIELD_PRENOMS" \
      -v idxout="$PROBE_IDX" -v namesfile="$PROBE_NAMES" '
    BEGIN {
      while ((getline line < namesfile) > 0) { cnt++; names[cnt] = line }
      close(namesfile)
      seed = 42
      for (i = 1; i <= n; i++) {
        seed = (seed * 1103515245 + 12345) % 2147483648
        idx = (seed % maxidx) + 1
        print idx > idxout
        split(names[idx], f, "\t")
        if (i % 2 == 0) {
          printf "{\"query\":{\"match\":{\"%s\":\"%s\"}},\"size\":10}\n", fnom, f[1]
        } else {
          printf "{\"query\":{\"bool\":{\"must\":[{\"match\":{\"%s\":\"%s\"}},{\"match\":{\"%s\":\"%s\"}}]}},\"size\":10}\n", fnom, f[1], fpre, f[2]
        }
      }
      close(idxout)
      exit
    }
  ' > "$PROBE_BODIES" || { err "échec génération probe_rand_bodies.ndjson"; exit 1; }
fi
[ "$(wc -l < "$PROBE_IDX" 2>/dev/null || echo 0)" -eq "$PROBE_REQUESTS" ] || {
  err "probe_idx.txt invalide : nombre de lignes différent de $PROBE_REQUESTS"; exit 1;
}
[ "$(wc -l < "$PROBE_BODIES" 2>/dev/null || echo 0)" -eq "$PROBE_REQUESTS" ] || {
  err "probe_rand_bodies.ndjson invalide : nombre de lignes différent de $PROBE_REQUESTS"; exit 1;
}
if [ "$SURCH_SOURCE_FETCH_PROFILE" = "1" ]; then
  probe_match_count=$(grep -c '"query":{"match"' "$PROBE_BODIES" 2>/dev/null || true)
  probe_bool_count=$(grep -c '"query":{"bool"' "$PROBE_BODIES" 2>/dev/null || true)
  cold_match_count=$(head -n 50 "$PROBE_BODIES" | grep -c '"query":{"match"' || true)
  cold_bool_count=$(head -n 50 "$PROBE_BODIES" | grep -c '"query":{"bool"' || true)
  [ "$probe_match_count" -eq 500 ] && [ "$probe_bool_count" -eq 500 ] \
    && [ "$cold_match_count" -eq 25 ] && [ "$cold_bool_count" -eq 25 ] || {
      err "mix L2 invalide : warm match/bool=$probe_match_count/$probe_bool_count, cold=$cold_match_count/$cold_bool_count"; exit 1;
    }
fi
log "sonde random prête : $PROBE_REQUESTS requêtes pré-générées"

# L2 : toutes les sondes partent de corps pré-générés et les temps bruts sont
# conservés. Le témoin est volontairement la même séquence random, mais
# `size:0` : le code search court-circuite alors documents_by_internal_ids.
if [ "$PROBE_CACHE_STALE" = "1" ] || [ ! -s "$PROBE_FIXED_BODIES" ] || [ "$(wc -l < "$PROBE_FIXED_BODIES")" -ne "$PROBE_REQUESTS" ]; then
  awk -v n="$PROBE_REQUESTS" -v fnom="$PROBE_FIELD_NOM" -v term="$PROBE_FIXED_TERM" \
    'BEGIN { for (i = 1; i <= n; i++) printf "{\"query\":{\"match\":{\"%s\":\"%s\"}},\"size\":10}\n", fnom, term }' \
    > "$PROBE_FIXED_BODIES" || { err "échec génération probe_fixed_bodies.ndjson"; exit 1; }
fi
if [ "$PROBE_CACHE_STALE" = "1" ] || [ ! -s "$PROBE_CONTROL_BODIES" ] || [ "$(wc -l < "$PROBE_CONTROL_BODIES")" -ne "$PROBE_REQUESTS" ]; then
  sed 's/"size":10}/"size":0}/' "$PROBE_BODIES" > "$PROBE_CONTROL_BODIES" \
    || { err "échec génération probe_no_source_bodies.ndjson"; exit 1; }
fi
[ "$(wc -l < "$PROBE_FIXED_BODIES" 2>/dev/null || echo 0)" -eq "$PROBE_REQUESTS" ] || {
  err "probe_fixed_bodies.ndjson invalide : nombre de lignes différent de $PROBE_REQUESTS"; exit 1;
}
[ "$(wc -l < "$PROBE_CONTROL_BODIES" 2>/dev/null || echo 0)" -eq "$PROBE_REQUESTS" ] || {
  err "probe_no_source_bodies.ndjson invalide : nombre de lignes différent de $PROBE_REQUESTS"; exit 1;
}
[ "$(grep -c '"size":0}' "$PROBE_CONTROL_BODIES" 2>/dev/null || echo 0)" -eq "$PROBE_REQUESTS" ] || {
  err "probe_no_source_bodies.ndjson ne contient pas exactement $PROBE_REQUESTS témoins size:0"; exit 1;
}
printf '%s\nfingerprint=%s\n' "$PROBE_MANIFEST_PAYLOAD" "$PROBE_FINGERPRINT" > "$PROBE_MANIFEST" \
  || { err "écriture manifeste de sondes impossible"; exit 1; }
fi

# Le feeder ne doit jamais retomber dans l'overlay Docker. Chaque moteur reçoit
# son sous-répertoire dédié ; cela permet de nettoyer sans toucher aux fichiers
# éventuellement présents dans FEEDER_TMP_DIR, même après un échec ou un signal.
FEEDER_TMP_ACTIVE_DIR=""
cleanup_feeder_tmp(){
  local dir="${1:-}"
  [ -n "$dir" ] || return 0
  rm -f -- "$dir"/chunk_* "$dir"/resp.json || {
    err "nettoyage feeder impossible : $dir"
    return 1
  }
  rmdir -- "$dir" 2>/dev/null || true
}

cleanup_fair_ab(){
  cleanup_feeder_tmp "$FEEDER_TMP_ACTIVE_DIR" || true
  docker rm -f fairab-es fairab-surch >/dev/null 2>&1
  docker volume rm fairab-vol-es fairab-vol-surch >/dev/null 2>&1
  docker network rm "$NET" >/dev/null 2>&1
}

prepare_feeder_tmp(){
  local engine="$1"
  local dir
  local bulk_bytes
  local required_bytes
  local available_kib
  local available_bytes
  local required_mib
  local available_mib
  local docker_root
  local feeder_fs
  local docker_fs
  local feeder_type
  dir="$FEEDER_TMP_DIR/$engine"
  mkdir -p "$dir" || { err "création répertoire feeder impossible : $dir"; return 1; }
  cleanup_feeder_tmp "$dir" || return 1
  mkdir -p "$dir" || { err "recréation répertoire feeder impossible : $dir"; return 1; }

  # La copie split est de même taille que le bulk ; la marge couvre la réponse
  # courante, les métadonnées de milliers de fichiers et les écarts de blocs.
  bulk_bytes=$(wc -c < "$BULK" 2>/dev/null) || { err "taille bulk illisible : $BULK"; return 1; }
  required_bytes=$(( bulk_bytes + FEEDER_TMP_MARGIN_MIB * 1024 * 1024 ))
  available_kib=$(df -Pk "$dir" | awk 'NR == 2 { print $4 }')
  available_bytes=$(( ${available_kib:-0} * 1024 ))
  required_mib=$(( (required_bytes + 1024 * 1024 - 1) / 1024 / 1024 ))
  available_mib=$(( available_bytes / 1024 / 1024 ))
  if [ "$available_bytes" -lt "$required_bytes" ]; then
    err "préflight feeder : FEEDER_TMP_DIR=$FEEDER_TMP_DIR manque d'espace — requis ${required_mib} Mio (bulk $(( bulk_bytes / 1024 / 1024 )) Mio + marge ${FEEDER_TMP_MARGIN_MIB} Mio), disponible ${available_mib} Mio"
    return 1
  fi

  feeder_type=$(stat -fc %T "$dir" 2>/dev/null || true)
  if [ "$feeder_type" = "tmpfs" ]; then
    err "préflight feeder : FEEDER_TMP_DIR=$FEEDER_TMP_DIR est sur tmpfs ; choisir un disque hôte avec ${required_mib} Mio libres"
    return 1
  fi
  docker_root=$(docker info --format '{{.DockerRootDir}}' 2>/dev/null) || {
    err "préflight feeder : docker info impossible (data-root inconnu)"
    return 1
  }
  feeder_fs=$(df -Pk "$dir" | awk 'NR == 2 { print $1 }')
  docker_fs=$(df -Pk "$docker_root" | awk 'NR == 2 { print $1 }')
  if [ -z "$feeder_fs" ] || [ -z "$docker_fs" ]; then
    err "préflight feeder : système de fichiers illisible (feeder=$dir, data-root=$docker_root)"
    return 1
  fi
  # Partager le système de fichiers du data-root n'est un problème que si l'espace
  # ne suffit pas aux DEUX simultanément : chunks du feeder (~15 Gio) + index Surch
  # (~12,3 Gio) + images. C'est ce cumul qui a fait échouer la VM OVH (volume de
  # 30 Gio), pas le partage en soi — une machine à disque unique de 150 Gio l'absorbe
  # sans difficulté. On exige donc l'espace cumulé, pas des disques distincts.
  if [ "$feeder_fs" = "$docker_fs" ]; then
    feeder_shared_required=$(( required_mib + 20480 ))
    if [ "$available_mib" -lt "$feeder_shared_required" ]; then
      err "préflight feeder : FEEDER_TMP_DIR=$FEEDER_TMP_DIR partage $feeder_fs avec le data-root Docker=$docker_root et l'espace cumulé est insuffisant (${available_mib} Mio disponibles < ${feeder_shared_required} requis = ${required_mib} chunks + 20480 index/images) ; choisir un disque distinct ou libérer de l'espace"
      return 1
    fi
    log "feeder : système de fichiers $feeder_fs partagé avec le data-root, mais espace cumulé suffisant (${available_mib} Mio >= ${feeder_shared_required})"
  fi

  FEEDER_TMP_ACTIVE_DIR="$dir"
  log "feeder : chunks sur $dir (requis ${required_mib} Mio, disponible ${available_mib} Mio ; data-root Docker=$docker_root)"
}

trap cleanup_fair_ab EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

docker network create "$NET" >/dev/null 2>&1 || true

# ---- helper : mesure RSS conteneur (memory.current, page-cache inclus) ----
sample_rss(){ docker stats --no-stream --format '{{.MemUsage}}' "$1" 2>/dev/null | awk '{print $1}'; }

# Les fichiers de séries restent possédés par le runner. Le conteneur curl ne
# reçoit qu'un mount lecture seule des corps et écrit le couple client/réponse
# sur sa sortie standard : aucun UID de curlimages/curl ne peut alors rendre
# un bind mount hôte vide ou partiellement écrit.
probe_series_file_is_valid(){
  local raw="$1"
  local wanted="$2"
  local phase="$3"
  local series="$4"
  local got
  got=$(wc -l < "$raw" 2>/dev/null); got=${got:-0}
  if [ "$got" -ne "$wanted" ]; then
    PROBE_CAPTURE_REASON="${phase}_${series}_line_count_${got}_of_${wanted}"
    return 1
  fi
  if ! awk 'NF != 1 || $1 !~ /^[0-9]+([.][0-9]+)?$/ || ($1 + 0) < 0 { exit 1 }' "$raw"; then
    PROBE_CAPTURE_REASON="${phase}_${series}_non_numeric_sample"
    return 1
  fi
}

# Le coût de sonde peut être légèrement négatif à l'unité près : `took` est
# arrondi par le moteur, alors que le temps client est une durée continue.
probe_overhead_file_is_valid(){
  local raw="$1"
  local wanted="$2"
  local phase="$3"
  local got
  got=$(wc -l < "$raw" 2>/dev/null); got=${got:-0}
  if [ "$got" -ne "$wanted" ]; then
    PROBE_CAPTURE_REASON="${phase}_probe_overhead_line_count_${got}_of_${wanted}"
    return 1
  fi
  if ! awk 'NF != 1 || $1 !~ /^-?[0-9]+([.][0-9]+)?$/ { exit 1 }' "$raw"; then
    PROBE_CAPTURE_REASON="${phase}_probe_overhead_non_numeric_sample"
    return 1
  fi
}

# Décode les réponses après une invocation curl. `took` et hits.total.value
# font partie du contrat Elasticsearch compatible ; une réponse sans l'un des
# deux, ou une requête qui ne matche rien, invalide la phase entière.
decode_probe_capture(){
  local capture="$1"
  local client_raw="$2"
  local took_raw="$3"
  local overhead_raw="$4"
  local wanted="$5"
  local phase="$6"
  if ! awk -F '\t' '
    NF != 2 || $1 !~ /^[0-9]+([.][0-9]+)?$/ || $2 !~ /^\{/ { exit 1 }
    { print $1 }
  ' "$capture" > "$client_raw"; then
    PROBE_CAPTURE_REASON="${phase}_client_or_response_malformed"
    return 1
  fi
  if ! awk -F '\t' '{ sub(/^[^\t]*\t/, ""); print }' "$capture" \
    | jq -er 'if (.took | type) == "number" and .took >= 0 then .took else error("took absent ou invalide") end' \
      > "$took_raw"; then
    PROBE_CAPTURE_REASON="${phase}_took_missing_or_invalid"
    return 1
  fi
  if ! awk -F '\t' '{ sub(/^[^\t]*\t/, ""); print }' "$capture" \
    | jq -er 'if (.hits.total.value | type) == "number" and .hits.total.value > 0 then .hits.total.value else error("zero hit ou hits.total.value invalide") end' \
      >/dev/null; then
    PROBE_CAPTURE_REASON="${phase}_zero_hits_or_hits_total_invalid"
    return 1
  fi
  if ! probe_series_file_is_valid "$client_raw" "$wanted" "$phase" client_s \
     || ! probe_series_file_is_valid "$took_raw" "$wanted" "$phase" took_ms; then
    return 1
  fi
  if ! awk 'NR == FNR { client[NR] = $1; next } { printf "%.6f\n", client[FNR] * 1000 - $1 }' \
    "$client_raw" "$took_raw" > "$overhead_raw"; then
    PROBE_CAPTURE_REASON="${phase}_probe_overhead_compute_failed"
    return 1
  fi
  probe_overhead_file_is_valid "$overhead_raw" "$wanted" "$phase"
}

# Écrit les séries client (s), moteur `took` (ms) et leur écart (ms). Une
# seule invocation curl porte toutes les requêtes de la phase : `--next`
# sépare les corps, tout en laissant libcurl réemployer ses connexions entre
# transferts. Chaque URL conserve `request_cache=false` : ES désactive ainsi
# son shard request cache, y compris pour le témoin `size:0`. Le démarrage du
# conteneur reste hors `time_total`.
capture_probe_samples(){
  local base="$1"
  local bodies="$2"
  local client_raw="$3"
  local took_raw="$4"
  local overhead_raw="$5"
  local wanted="$6"
  local phase="$7"
  local responses_raw="${8:-}"
  local capture="$client_raw.capture"
  PROBE_CAPTURE_REASON=""
  : > "$client_raw"; : > "$took_raw"; : > "$overhead_raw"; : > "$capture"
  if ! docker run --rm $PROBE_AUXCAP --network "$NET" \
    -v "$bodies:/bodies.ndjson:ro" curlimages/curl:8.10.1 sh -eu -c '
      base=$1
      mkdir -p /tmp/request /tmp/response
      i=0
      set --
      while IFS= read -r body; do
        i=$((i + 1))
        name=$(printf "%06d" "$i")
        printf "%s\\n" "$body" > "/tmp/request/$name.json"
        [ "$i" -le 1 ] || set -- "$@" --next
        set -- "$@" --fail-with-body --silent --show-error \
          --output "/tmp/response/$name.json" --write-out "%{time_total}\\n" \
          "$base/deces_bench/_search?request_cache=false" \
          -H "Content-Type: application/json" --data-binary "@/tmp/request/$name.json"
      done < /bodies.ndjson
      [ "$i" -gt 0 ]
      curl --disable "$@" > /tmp/client_s
      [ "$(wc -l < /tmp/client_s)" -eq "$i" ]
      i=0
      for response in /tmp/response/*.json; do
        [ -s "$response" ]
        i=$((i + 1))
        client=$(sed -n "${i}p" /tmp/client_s)
        printf "%s\\t" "$client"
        tr -d "\\r\\n" < "$response"
        printf "\\n"
      done
      [ "$i" -eq "$(wc -l < /tmp/client_s)" ]
    ' sh "$base" > "$capture"; then
    PROBE_CAPTURE_REASON="${phase}_curl_exit_nonzero"
    return 1
  fi
  if ! decode_probe_capture "$capture" "$client_raw" "$took_raw" "$overhead_raw" "$wanted" "$phase"; then
    return 1
  fi
  # P2 conserve la réponse brute séparément du temps client. Cette dérivation
  # ne change pas les séries historiques et permet une parité A/B qui ignore
  # uniquement `took`, jamais les hits, scores, ordre ou _source.
  if [ -n "$responses_raw" ]; then
    if ! awk -F '\t' '{ sub(/^[^\t]*\t/, ""); print }' "$capture" > "$responses_raw" \
       || [ "$(wc -l < "$responses_raw" 2>/dev/null || echo 0)" -ne "$wanted" ]; then
      PROBE_CAPTURE_REASON="${phase}_responses_raw_capture_invalid"
      return 1
    fi
  fi
}

probe_quantiles(){
  local raw="$1"
  local scale="$2"
  sort -n "$raw" | awk -v scale="$scale" '
    function nearest_rank(n, q, raw, rank) {
      raw = n * q
      rank = int(raw)
      if (rank < raw) rank++
      return (rank < 1) ? 1 : rank
    }
    { a[NR] = $1 }
    END {
      if (NR == 0) exit 1
      p50 = nearest_rank(NR, 0.50)
      p95 = nearest_rank(NR, 0.95)
      p99 = nearest_rank(NR, 0.99)
      printf "%.2f %.2f %.2f", a[p50] * scale, a[p95] * scale, a[p99] * scale
    }'
}

# ================= ventilation par FORME de requête (besoin 1) =================
# La sonde dite « aléatoire » est un MÉLANGE 50/50 de `match` mono-champ et de
# `bool.must`. Les deux formes empruntent des chemins de code entièrement
# différents (P2 n'a optimisé que le `bool.must` fusionné, C2 que le `match`
# mono-terme streamé) : leurs quantiles agrégés produisent un ratio
# ININTERPRÉTABLE — c'est la faute exacte du « 4,13× » cité pendant des semaines.
# Les séries sont donc découpées par forme, et l'agrégat historique reste publié
# UNIQUEMENT étiqueté comme non concluant.
#
# La forme est lue DANS LE CORPS de la requête, jamais déduite d'une parité de
# ligne : une évolution du générateur ne peut donc pas réétiqueter silencieusement
# les séries. Un corps qui n'est ni `match` ni `bool.must` fait échouer la
# ventilation (fail-closed), il n'est jamais rangé dans un fourre-tout.
probe_form_vector(){
  local bodies="$1"
  local out="$2"
  local wanted="$3"
  local got
  # Classes explicites `[{]` / `[[]` plutôt que `\{` / `\[` : l'échappement
  # d'une accolade est ambigu avec les intervalles ERE et gawk 5 (VM) ne le
  # traite pas comme mawk (CI). Une classe est lue identiquement partout.
  awk '
    /^[{]"query":[{]"match":[{]/ { print "match"; next }
    /^[{]"query":[{]"bool":[{]"must":[[]/ { print "bool"; next }
    { exit 1 }
  ' "$bodies" > "$out" || return 1
  got=$(wc -l < "$out" 2>/dev/null); got=${got:-0}
  [ "$got" -eq "$wanted" ] && [ "$wanted" -gt 0 ]
}

probe_form_count(){
  local forms="$1"
  local form="$2"
  awk -v form="$form" '$1 == form { total++ } END { printf "%d", total + 0 }' "$forms"
}

# Découpe une série alignée ligne à ligne sur le vecteur de formes. Le garde
# `[ -s "$forms" ]` n'est pas décoratif : avec un premier fichier VIDE, le
# `NR == FNR` d'awk resterait vrai sur la première ligne du second fichier et
# consommerait silencieusement un échantillon.
probe_split_series_by_form(){
  local src="$1"
  local forms="$2"
  local form="$3"
  local out="$4"
  local wanted="$5"
  local got
  [ -s "$forms" ] || return 1
  [ -s "$src" ] || return 1
  awk -v form="$form" '
    NR == FNR { kind[FNR] = $1; next }
    kind[FNR] == form { print }
  ' "$forms" "$src" > "$out" || return 1
  got=$(wc -l < "$out" 2>/dev/null); got=${got:-0}
  [ "$got" -eq "$wanted" ]
}

# Nombre de corps `match` dont le NOM est mono-token ASCII après asciifolding +
# lowercase, c'est-à-dire la BORNE BASSE des requêtes que le chemin C2 doit
# servir. `NormAnalyzer` coupe sur `!char::is_alphanumeric()`
# (crates/surch-analysis/src/lib.rs:98) : tout terme reconnu mono-token par cette
# table l'est aussi pour le moteur, alors que l'inverse est faux (un caractère
# alphanumérique Unicode absent de la table est compté « multi » ici et
# « mono » par le moteur). L'inclusion ne va donc que dans un sens, et c'est
# exactement ce qui rend cette valeur utilisable comme borne BASSE.
probe_mono_token_match_count(){
  local bodies="$1"
  local field="$2"
  awk -f "$P2_ASCIIFOLD_AWK" -f <(printf '%s\n' '
    {
      pattern = "\"query\":{\"match\":{\"" field "\":\""
      start = index($0, pattern)
      if (start == 0) next
      rest = substr($0, start + length(pattern))
      quote = index(rest, "\"")
      if (quote == 0) next
      value = substr(rest, 1, quote - 1)
      if (p2_analysed_nom(value) ~ /^[a-z0-9]+$/) total++
    }
    END { printf "%d", total + 0 }
  ') -v field="$field" "$bodies"
}

# Publie les quantiles SÉPARÉMENT par forme pour une phase, avec les séries
# brutes correspondantes (matière première d'un bootstrap/IC95 par forme). Rien
# n'est agrégé ici : l'agrégat historique reste publié ailleurs, explicitement
# étiqueté `lat_rand_form_mix_not_conclusive`.
# Renseigne PROBE_FORM_STATS_REASON et rend un statut non nul dès qu'une série
# est incomplète — une ventilation partielle est une invalidité, pas un résultat.
probe_publish_form_stats(){
  local phase="$1"
  local bodies="$2"
  local client="$3"
  local took="$4"
  local overhead="$5"
  local wanted="$6"
  local forms="$OUT_DIR/$ENGINE.forms.$phase.txt"
  local form
  local count
  local spec
  local metric
  local src
  local scale
  local suffix
  local out
  local q50
  local q95
  local q99
  local published=0
  PROBE_FORM_STATS_REASON=""
  if ! probe_form_vector "$bodies" "$forms" "$wanted"; then
    PROBE_FORM_STATS_REASON="${phase}_form_vector_invalid"
    return 1
  fi
  for form in match bool; do
    count=$(probe_form_count "$forms" "$form")
    [ "$count" -gt 0 ] || continue
    for spec in "client:$client:1000:_s" "took:$took:1:_ms" "probe:$overhead:1:_ms"; do
      metric=${spec%%:*}; spec=${spec#*:}
      src=${spec%%:*}; spec=${spec#*:}
      scale=${spec%%:*}; suffix=${spec#*:}
      out="$OUT_DIR/$ENGINE.by_form.$phase.$form.$metric$suffix"
      if ! probe_split_series_by_form "$src" "$forms" "$form" "$out" "$count"; then
        PROBE_FORM_STATS_REASON="${phase}_${form}_${metric}_split_invalid"
        return 1
      fi
      # `probe_quantiles` n'émet PAS de saut de ligne final : `read` renseigne
      # bien les trois variables puis retourne 1 à EOF. Tester son statut
      # invaliderait donc une série pourtant complète (même piège que
      # `p2_quantiles_with_max`). On valide les VALEURS, pas le statut.
      q50=""; q95=""; q99=""
      read -r q50 q95 q99 < <(probe_quantiles "$out" "$scale") || true
      if ! printf '%s %s %s\n' "$q50" "$q95" "$q99" \
        | awk 'NF != 3 { exit 1 } { for (i = 1; i <= 3; i++) if ($i !~ /^-?[0-9]+([.][0-9]+)?$/) exit 1 }'; then
        PROBE_FORM_STATS_REASON="${phase}_${form}_${metric}_quantiles_invalid"
        return 1
      fi
      printf '{"engine":"%s","phase":"%s","form":"%s","metric":"%s","unit":"ms","n":%s,"raw_file":"%s","p50":%s,"p95":%s,"p99":%s}\n' \
        "$ENGINE" "$phase" "$form" "$metric" "$count" "$out" "$q50" "$q95" "$q99" >> "$PROBE_BY_FORM_JSONL" || {
          PROBE_FORM_STATS_REASON="${phase}_${form}_${metric}_jsonl_write_failed"
          return 1
        }
      published=$((published + 1))
    done
  done
  if [ "$published" -eq 0 ]; then
    PROBE_FORM_STATS_REASON="${phase}_no_form_published"
    return 1
  fi
}
# Ratios surch/ES PAR FORME. Aucun agrégat n'est produit ici, et c'est
# volontaire : un ratio toutes formes confondues mélange une moitié optimisée
# par P2 (`bool.must`) et une moitié optimisée par C2 (`match` mono-terme), donc
# il ne veut rien dire — c'est exactement le défaut du « 4,13× ». L'appariement
# est vérifié enregistrement par enregistrement (même phase, même forme, même
# métrique, même effectif) : un ratio ne peut pas être calculé entre deux
# populations différentes.
# Contrat de sortie : raison dans BY_FORM_RATIOS_REASON, pas de $(...).
# APPARIEMENT des deux ventilations, NOMMÉ et DIAGNOSTICABLE.
#
# Défaut fermé ici : jusqu'à ce lot, un effectif divergent — typiquement un
# moteur qui obtient sa série froide et pas l'autre — faisait lever `error(...)`
# au filtre de ratios, et l'unique trace était un `by-form-ratios.jsonl` de
# 0 OCTET. Le livrable central (les ratios par forme contre ES) disparaissait
# donc en silence, sans dire QUELLES clés divergeaient.
#
# Cette fonction compare les populations AVANT tout calcul et écrit un rapport
# listant les clés en défaut : présentes d'un seul côté, ou appariées mais
# d'effectif `n` différent, ou dupliquées à l'intérieur d'un même fichier.
# Contrat de sortie : BY_FORM_PAIRING_REASON / BY_FORM_PAIRING_REPORT, jamais
# sous $(...).
by_form_pairing_report(){
  local es_jsonl="$1"
  local surch_jsonl="$2"
  local out="$3"
  BY_FORM_PAIRING_REASON=""
  BY_FORM_PAIRING_REPORT="$out"
  if ! jq -n --slurpfile es "$es_jsonl" --slurpfile surch "$surch_jsonl" '
    def key: [.phase, .form, .metric] | @json;
    ($es | map({(key): .n}) | add // {}) as $ei
    | ($surch | map({(key): .n}) | add // {}) as $si
    | {es_records: ($es | length), es_keys: ($ei | keys | length),
       surch_records: ($surch | length), surch_keys: ($si | keys | length),
       only_es: [ $ei | keys[] as $k | select(($si | has($k)) | not) | $k ],
       only_surch: [ $si | keys[] as $k | select(($ei | has($k)) | not) | $k ],
       n_mismatch: [ $ei | keys[] as $k
                     | select($si | has($k))
                     | ($ei | .[$k]) as $en
                     | ($si | .[$k]) as $sn
                     | select($en != $sn)
                     | {key: $k, es_n: $en, surch_n: $sn} ]}
  ' > "$out" 2>/dev/null; then
    BY_FORM_PAIRING_REASON="by_form_pairing_report_jq_error"
    return 1
  fi
  if jq -e '
    (.only_es | length) == 0 and (.only_surch | length) == 0 and (.n_mismatch | length) == 0
    and .es_records == .es_keys and .surch_records == .surch_keys
    and .es_records == .surch_records and .es_records > 0
  ' "$out" > /dev/null 2>&1; then
    rm -f "$out"
    return 0
  fi
  BY_FORM_PAIRING_REASON=$(jq -r '
    "by_form_population_mismatch"
    + "_only_es_" + ((.only_es | length) | tostring)
    + "_only_surch_" + ((.only_surch | length) | tostring)
    + "_n_mismatch_" + ((.n_mismatch | length) | tostring)
    + "_dup_es_" + ((.es_records - .es_keys) | tostring)
    + "_dup_surch_" + ((.surch_records - .surch_keys) | tostring)
  ' "$out" 2>/dev/null)
  [ -n "$BY_FORM_PAIRING_REASON" ] || BY_FORM_PAIRING_REASON="by_form_population_mismatch"
  return 1
}

# Phases dont la population (forme, métrique, effectif) est IDENTIQUE des deux
# côtés. Sert le repli explicite : quand l'axe froid est asymétrique, les ratios
# CHAUDS restent calculables sur des populations strictement appariées, et les
# phases écartées sont NOMMÉES — jamais retirées en silence.
# Contrat de sortie : BY_FORM_COMMON_PHASES / BY_FORM_EXCLUDED_PHASES.
by_form_common_phases(){
  local es_jsonl="$1"
  local surch_jsonl="$2"
  local common
  local all
  local phase
  local common_phase
  local kept
  BY_FORM_COMMON_PHASES=""
  BY_FORM_EXCLUDED_PHASES=""
  common=$(jq -rn --slurpfile es "$es_jsonl" --slurpfile surch "$surch_jsonl" '
    def key: [.form, .metric, .n] | @json;
    (($es + $surch) | map(.phase) | unique)
    | .[] as $p
    | ($es | map(select(.phase == $p) | key) | sort) as $ek
    | ($surch | map(select(.phase == $p) | key) | sort) as $sk
    | select(($ek | length) > 0 and $ek == $sk)
    | $p') || return 1
  all=$(jq -rn --slurpfile es "$es_jsonl" --slurpfile surch "$surch_jsonl" '
    (($es + $surch) | map(.phase) | unique) | .[]') || return 1
  BY_FORM_COMMON_PHASES=$(printf '%s' "$common" | tr '\n' ' ')
  for phase in $all; do
    kept=0
    # shellcheck disable=SC2086
    for common_phase in $common; do
      [ "$common_phase" = "$phase" ] && kept=1
    done
    [ "$kept" = 1 ] || BY_FORM_EXCLUDED_PHASES="$BY_FORM_EXCLUDED_PHASES$phase "
  done
}

# Filtre une ventilation sur une liste de phases (séparées par des espaces).
by_form_filter_phases(){
  local src="$1"
  local phases="$2"
  local out="$3"
  local phases_json
  # Découpage voulu sur les espaces : `$phases` est une liste, pas un mot.
  # shellcheck disable=SC2086
  phases_json=$(printf '%s\n' $phases | jq -Rsc 'split("\n") | map(select(length > 0))') || return 1
  # `index` rend 0 pour un premier élément trouvé, et 0 est VRAI en jq : la
  # comparaison explicite à `null` évite de dépendre de ce piège.
  jq -c --argjson phases "$phases_json" 'select((.phase as $p | $phases | index($p)) != null)' "$src" > "$out" || return 1
  [ -s "$out" ]
}

by_form_ratios(){
  local es_jsonl="$1"
  local surch_jsonl="$2"
  local out="$3"
  local jq_err_file
  BY_FORM_RATIOS_REASON=""
  if [ ! -s "$es_jsonl" ] || [ ! -s "$surch_jsonl" ]; then
    BY_FORM_RATIOS_REASON="by_form_jsonl_missing"
    rm -f "$out"
    return 1
  fi
  # Appariement d'abord : une divergence de population donne une invalidité
  # NOMMÉE et un rapport de clés, plus jamais un fichier de ratios de 0 octet.
  if ! by_form_pairing_report "$es_jsonl" "$surch_jsonl" "$out.pairing.json"; then
    BY_FORM_RATIOS_REASON="$BY_FORM_PAIRING_REASON"
    err "by_form_ratios : populations non appariées ($BY_FORM_RATIOS_REASON) — détail : $out.pairing.json"
    rm -f "$out"
    return 1
  fi
  jq_err_file="$OUT_DIR/.by_form_ratios_jq_stderr.$$"
  # Filtre volontairement limité à jq 1.6 (version du runner CI) : pas
  # d'interpolation `\(…)` dans `error`, pas d'indexation d'une variable par une
  # pipeline (`$v[expr]`), seulement `.[$k]`, `map`, `add` et `+` sur chaînes.
  if ! jq -c --slurpfile es "$es_jsonl" --slurpfile surch "$surch_jsonl" -n '
    def key: [.phase, .form, .metric] | @json;
    def ratio($a; $b): if ($a | type) != "number" or ($b | type) != "number" or $a == 0 then null else $b / $a end;
    if ($es | length) == 0 or ($es | length) != ($surch | length)
    then error("effectifs de ventilation par forme differents entre moteurs")
    else . end
    | ($es | map({(key): .}) | add) as $index
    | $surch[]
    | . as $s
    | ($s | key) as $k
    | ($index | .[$k]) as $e
    | if $e == null then error("enregistrement par forme absent cote ES: " + $k) else . end
    | if $e.n != $s.n then error("effectifs apparies differents: " + $k) else . end
    | {phase: $s.phase, form: $s.form, metric: $s.metric, unit: $s.unit, n: $s.n,
       aggregate: false,
       es: {p50: $e.p50, p95: $e.p95, p99: $e.p99, raw_file: $e.raw_file},
       surch: {p50: $s.p50, p95: $s.p95, p99: $s.p99, raw_file: $s.raw_file},
       surch_over_es: {p50: ratio($e.p50; $s.p50), p95: ratio($e.p95; $s.p95), p99: ratio($e.p99; $s.p99)}}
  ' > "$out" 2>"$jq_err_file"; then
    err "by_form_ratios : jq a échoué : $(cat "$jq_err_file" 2>/dev/null)"
    rm -f "$jq_err_file"
    BY_FORM_RATIOS_REASON="by_form_ratios_jq_error"
    # Un fichier de ratios VIDE est le pire des artefacts : il ressemble à un
    # résultat. Il est détruit, la raison porte seule le diagnostic.
    rm -f "$out"
    return 1
  fi
  rm -f "$jq_err_file"
  [ -s "$out" ] || { BY_FORM_RATIOS_REASON="by_form_ratios_empty"; rm -f "$out"; return 1; }
}

# État de publication des ratios, TOUJOURS écrit — succès comme échec. C'est lui
# qui interdit le « fichier de 0 octet passé sous silence » : même quand aucun
# ratio n'est produit, un artefact dit lequel, pourquoi, et sur quelles phases.
by_form_ratios_status(){
  local status_out="$1"
  local ratios="$2"
  local records=0
  if [ -s "$ratios" ]; then
    records=$(wc -l < "$ratios" 2>/dev/null)
    records=${records:-0}
  fi
  printf '{"scope":"%s","valid":%s,"reason":%s,"included_phases":"%s","excluded_phases":"%s","ratio_records":%s,"ratios_file":%s}\n' \
    "$BY_FORM_PUBLISH_SCOPE" "$BY_FORM_PUBLISH_VALID" \
    "$( [ -n "$BY_FORM_PUBLISH_REASON" ] && printf '"%s"' "$BY_FORM_PUBLISH_REASON" || printf 'null' )" \
    "$BY_FORM_PUBLISH_INCLUDED" "$BY_FORM_PUBLISH_EXCLUDED" "$records" \
    "$( [ -s "$ratios" ] && printf '"%s"' "$ratios" || printf 'null' )" \
    > "$status_out"
}

# Publication des ratios par forme, avec repli NOMMÉ sur les phases communes.
#
# Règle non négociable : jamais un ratio entre deux populations différentes. Le
# repli ne relâche donc PAS l'appariement — il restreint le périmètre à des
# phases strictement appariées des deux côtés, et NOMME celles qu'il écarte.
# Il n'est toléré que pour la phase `cold` (asymétrie froide connue et déjà
# rapportée par `cold-axis.json`) : toute autre divergence est un défaut du
# harnais ou de la sonde, et fait échouer le run.
# Contrat de sortie : globales BY_FORM_PUBLISH_*, ne pas appeler sous $(...).
by_form_ratios_publish(){
  local es_jsonl="$1"
  local surch_jsonl="$2"
  local out="$3"
  local status_out="$4"
  local excluded
  local phase
  local es_subset
  local surch_subset
  BY_FORM_PUBLISH_SCOPE="all_phases"
  BY_FORM_PUBLISH_VALID=false
  BY_FORM_PUBLISH_REASON=""
  BY_FORM_PUBLISH_INCLUDED="all"
  BY_FORM_PUBLISH_EXCLUDED=""
  BY_FORM_COMMON_PHASES=""
  BY_FORM_EXCLUDED_PHASES=""
  if by_form_ratios "$es_jsonl" "$surch_jsonl" "$out"; then
    BY_FORM_PUBLISH_VALID=true
    by_form_ratios_status "$status_out" "$out"
    return 0
  fi
  BY_FORM_PUBLISH_REASON="$BY_FORM_RATIOS_REASON"
  case "$BY_FORM_RATIOS_REASON" in
    by_form_population_mismatch*) ;;
    *) by_form_ratios_status "$status_out" "$out"; return 1;;
  esac
  if ! by_form_common_phases "$es_jsonl" "$surch_jsonl"; then
    BY_FORM_PUBLISH_REASON="by_form_common_phases_failed"
    by_form_ratios_status "$status_out" "$out"
    return 1
  fi
  excluded="$BY_FORM_EXCLUDED_PHASES"
  BY_FORM_PUBLISH_EXCLUDED="$excluded"
  BY_FORM_PUBLISH_INCLUDED="$BY_FORM_COMMON_PHASES"
  # Découpage voulu sur les espaces : la liste de phases n'est pas un mot.
  # shellcheck disable=SC2086
  for phase in $excluded; do
    if [ "$phase" != "cold" ]; then
      BY_FORM_PUBLISH_REASON="by_form_population_mismatch_outside_cold_phase_$phase"
      by_form_ratios_status "$status_out" "$out"
      return 1
    fi
  done
  if [ -z "$BY_FORM_COMMON_PHASES" ]; then
    BY_FORM_PUBLISH_REASON="by_form_no_common_phase"
    by_form_ratios_status "$status_out" "$out"
    return 1
  fi
  es_subset="$es_jsonl.common"
  surch_subset="$surch_jsonl.common"
  if ! by_form_filter_phases "$es_jsonl" "$BY_FORM_COMMON_PHASES" "$es_subset" \
     || ! by_form_filter_phases "$surch_jsonl" "$BY_FORM_COMMON_PHASES" "$surch_subset"; then
    BY_FORM_PUBLISH_REASON="by_form_common_subset_filter_failed"
    by_form_ratios_status "$status_out" "$out"
    return 1
  fi
  if ! by_form_ratios "$es_subset" "$surch_subset" "$out"; then
    BY_FORM_PUBLISH_REASON="${BY_FORM_RATIOS_REASON:-by_form_common_subset_ratio_failed}"
    by_form_ratios_status "$status_out" "$out"
    return 1
  fi
  BY_FORM_PUBLISH_SCOPE="common_phases"
  BY_FORM_PUBLISH_VALID=true
  BY_FORM_PUBLISH_REASON="cold_phase_excluded_from_ratios"
  err "ratios par forme : phase(s) écartée(s) faute d'appariement entre moteurs — [ $excluded]. Les ratios publiés portent UNIQUEMENT sur [ $BY_FORM_COMMON_PHASES] ; l'axe froid est INVALIDE et n'est comparé nulle part."
  by_form_ratios_status "$status_out" "$out"
}
# ============================ fin ventilation par forme ========================

# =================== sonde froide : évaluation d'une tentative ================
# Une tentative de reclaim n'est plus jugée sur le code de retour de l'écriture
# dans `memory.reclaim` (EAGAIN dès que la cible intégrale n'est pas atteinte)
# mais sur la FRACTION DE CACHE RÉELLEMENT ÉVINCÉE, mesurée avant/après dans
# `memory.stat file`. Le seuil est PRÉ-ENGAGÉ, identique aux deux moteurs.
#
# La division entière tronque : 79,9 % est lu 79 %, donc REFUSÉ à seuil 80. Le
# biais est conservateur — il ne peut pas rendre une série plus chaude que ce
# qu'elle est.
#
# Contrat de sortie : globales COLD_RECLAIM_*, ne pas appeler sous $(...).
cold_reclaim_evaluate(){
  local before="$1"
  local after="$2"
  COLD_RECLAIM_EVICTED_BYTES=0
  COLD_RECLAIM_EVICTED_PERCENT=0
  COLD_RECLAIM_RESIDUAL_BYTES="$after"
  COLD_RECLAIM_GAP_PERCENT=0
  COLD_RECLAIM_VERDICT=""
  case "$before" in ''|*[!0-9]*) COLD_RECLAIM_VERDICT="file_before_invalid"; return 1;; esac
  case "$after" in ''|*[!0-9]*) COLD_RECLAIM_VERDICT="file_after_invalid"; return 1;; esac
  if [ "$after" -lt "$before" ]; then
    COLD_RECLAIM_EVICTED_BYTES=$(( before - after ))
  fi
  if [ "$before" -le 0 ]; then
    # Pas de cache avant la requête : rien à évincer, la lecture est froide.
    COLD_RECLAIM_EVICTED_PERCENT=100
  else
    COLD_RECLAIM_EVICTED_PERCENT=$(( COLD_RECLAIM_EVICTED_BYTES * 100 / before ))
  fi
  # Plancher absolu : quelques Mio de cache résiduel ne réchauffent pas un index
  # de plusieurs Gio, quelle que soit la fraction relative.
  if [ "$after" -le "$COLD_FILE_CACHE_FLOOR_BYTES" ]; then
    COLD_RECLAIM_VERDICT="ok_residual_under_floor"
    return 0
  fi
  if [ "$COLD_RECLAIM_EVICTED_PERCENT" -ge "$COLD_RECLAIM_MIN_EVICTED_PERCENT" ]; then
    COLD_RECLAIM_VERDICT="ok"
    return 0
  fi
  COLD_RECLAIM_GAP_PERCENT=$(( COLD_RECLAIM_MIN_EVICTED_PERCENT - COLD_RECLAIM_EVICTED_PERCENT ))
  COLD_RECLAIM_VERDICT="below_floor"
  return 1
}

# Synthèse de l'audit TSV : c'est elle qui rend la sonde INTERPRÉTABLE. Une
# sonde froide dont on ignore le degré de froideur ne vaut rien.
# Colonnes attendues (cf. capture_cold_samples) :
#   1 request_no  2 file_before  3 file_after  4 file_after_max  5 memory_current
#   6 reclaim_target  7 write_rc  8 evicted_bytes  9 evicted_percent
#   10 min_evicted_percent  11 verdict
# Contrat de sortie : globales COLD_AUDIT_*, ne pas appeler sous $(...).
cold_reclaim_audit_summary(){
  local audit="$1"
  local summary
  COLD_AUDIT_RECORDS=0
  COLD_AUDIT_EVICTED_MIN_PERCENT="null"
  COLD_AUDIT_EVICTED_P50_PERCENT="null"
  COLD_AUDIT_EVICTED_MAX_PERCENT="null"
  COLD_AUDIT_BELOW_FLOOR=0
  [ -s "$audit" ] || return 1
  summary=$(awk -F'\t' '
    NF >= 11 && $9 ~ /^[0-9]+$/ {
      v[++n] = $9 + 0
      if ($11 != "ok" && $11 != "ok_residual_under_floor") below++
    }
    END {
      if (n == 0) exit 1
      for (i = 1; i < n; i++)
        for (j = i + 1; j <= n; j++)
          if (v[j] < v[i]) { t = v[i]; v[i] = v[j]; v[j] = t }
      # Même convention de rang que `probe_quantiles` : rang le plus proche par
      # excès, pour que les quantiles du harnais se lisent tous pareil.
      raw = n * 0.5
      rank = int(raw); if (rank < raw) rank++
      if (rank < 1) rank = 1
      printf "%d %d %d %d %d", n, v[1], v[rank], v[n], below + 0
    }' "$audit") || return 1
  read -r COLD_AUDIT_RECORDS COLD_AUDIT_EVICTED_MIN_PERCENT COLD_AUDIT_EVICTED_P50_PERCENT \
    COLD_AUDIT_EVICTED_MAX_PERCENT COLD_AUDIT_BELOW_FLOOR <<< "$summary"
  [ -n "$COLD_AUDIT_BELOW_FLOOR" ]
}

# SYMÉTRIE entre moteurs — exigence non négociable de l'axe froid.
# La comparaison n'est valide que si les DEUX moteurs ont subi le même
# traitement froid. Un moteur qui obtient sa série et l'autre non ne produit pas
# un « ratio partiel » : il produit une INVALIDITÉ NOMMÉE.
# Contrat de sortie : globales COLD_SYMMETRY_*, ne pas appeler sous $(...).
cold_axis_symmetry(){
  local es_json="$1"
  local surch_json="$2"
  local out="$3"
  local reason_json
  COLD_SYMMETRY_ES="missing"
  COLD_SYMMETRY_SURCH="missing"
  COLD_SYMMETRY_STATUS=""
  COLD_SYMMETRY_REASON=""
  if [ -s "$es_json" ]; then
    COLD_SYMMETRY_ES=$(jq -r 'if .cold_axis_valid == true then "valid" else "invalid" end' "$es_json" 2>/dev/null) \
      || COLD_SYMMETRY_ES="unreadable"
  fi
  if [ -s "$surch_json" ]; then
    COLD_SYMMETRY_SURCH=$(jq -r 'if .cold_axis_valid == true then "valid" else "invalid" end' "$surch_json" 2>/dev/null) \
      || COLD_SYMMETRY_SURCH="unreadable"
  fi
  [ -n "$COLD_SYMMETRY_ES" ] || COLD_SYMMETRY_ES="unreadable"
  [ -n "$COLD_SYMMETRY_SURCH" ] || COLD_SYMMETRY_SURCH="unreadable"
  case "$COLD_SYMMETRY_ES:$COLD_SYMMETRY_SURCH" in
    valid:valid)
      COLD_SYMMETRY_STATUS="symmetric_valid" ;;
    invalid:invalid|missing:missing|unreadable:unreadable)
      COLD_SYMMETRY_STATUS="symmetric_absent"
      COLD_SYMMETRY_REASON="cold_axis_unmeasured_on_both_engines_es_${COLD_SYMMETRY_ES}_surch_${COLD_SYMMETRY_SURCH}" ;;
    *)
      COLD_SYMMETRY_STATUS="asymmetric"
      COLD_SYMMETRY_REASON="cold_asymmetry_es_${COLD_SYMMETRY_ES}_surch_${COLD_SYMMETRY_SURCH}" ;;
  esac
  reason_json="null"
  [ -n "$COLD_SYMMETRY_REASON" ] && reason_json="\"$COLD_SYMMETRY_REASON\""
  printf '{"cold_axis_es":"%s","cold_axis_surch":"%s","status":"%s","reason":%s,"request_percent_engaged":%s,"min_evicted_percent_engaged":%s,"cold_axis_valid":%s}\n' \
    "$COLD_SYMMETRY_ES" "$COLD_SYMMETRY_SURCH" "$COLD_SYMMETRY_STATUS" "$reason_json" \
    "$COLD_RECLAIM_REQUEST_PERCENT" "$COLD_RECLAIM_MIN_EVICTED_PERCENT" \
    "$( [ "$COLD_SYMMETRY_STATUS" = "symmetric_valid" ] && printf 'true' || printf 'false' )" \
    > "$out" || return 1
  [ "$COLD_SYMMETRY_STATUS" = "symmetric_valid" ]
}
# ======================= fin sonde froide : évaluation =========================

# ============ ventilation DISQUE par composant (besoin 4) =====================
# L'axe disque doit être lu PAR COMPOSANT : D1 agit sur `_source`, D2/C5 sur les
# postings, et un total masque quel levier a payé. La ventilation existait déjà
# (elle a produit `_source` 7 248 Mio / postings 4 598 / subfields 1 047 / fst 0
# dans docs/paper/verdict-28M-6g-2026-07-11.md) mais n'était pas VÉRIFIÉE : une
# liste vide rendait cinq zéros indiscernables d'un index sans `_source`.
#
# Entrée : lignes « octets<espace>nom_de_fichier », exhaustives sur le volume.
# Contrat de sortie : globales DISK_VENT_* ; ne pas appeler sous $(...).
disk_ventilation_classify(){
  local listing="$1"
  local du_mib="$2"
  local fsize
  local fname
  local total_mib
  local tolerance_mib
  local gap_mib
  DISK_VENT_POSTINGS=0
  DISK_VENT_SUBFIELDS=0
  DISK_VENT_SOURCE=0
  DISK_VENT_FST_MERGE=0
  DISK_VENT_OTHER=0
  DISK_VENT_TOTAL=0
  DISK_VENT_FILES=0
  DISK_VENT_POSTINGS_FILES=0
  DISK_VENT_VALID=false
  DISK_VENT_REASON=""
  if [ -z "$listing" ]; then
    DISK_VENT_REASON="disk_ventilation_listing_empty"
    return 1
  fi
  while read -r fsize fname; do
    [ -n "$fname" ] || continue
    case "$fsize" in ''|*[!0-9]*)
      DISK_VENT_REASON="disk_ventilation_size_non_numeric"
      return 1;;
    esac
    DISK_VENT_FILES=$((DISK_VENT_FILES + 1))
    case "$fname" in
      surch-postings-*) DISK_VENT_POSTINGS=$((DISK_VENT_POSTINGS + fsize)); DISK_VENT_POSTINGS_FILES=$((DISK_VENT_POSTINGS_FILES + 1)) ;;
      surch-subfields-*) DISK_VENT_SUBFIELDS=$((DISK_VENT_SUBFIELDS + fsize)) ;;
      surch-source-*) DISK_VENT_SOURCE=$((DISK_VENT_SOURCE + fsize)) ;;
      surch-fst-merge-*) DISK_VENT_FST_MERGE=$((DISK_VENT_FST_MERGE + fsize)) ;;
      *) DISK_VENT_OTHER=$((DISK_VENT_OTHER + fsize)) ;;
    esac
  done <<< "$listing"
  DISK_VENT_TOTAL=$((DISK_VENT_POSTINGS + DISK_VENT_SUBFIELDS + DISK_VENT_SOURCE + DISK_VENT_FST_MERGE + DISK_VENT_OTHER))
  # Un composant à zéro est indiscernable d'une ventilation muette : sur un
  # index qui contient des documents, postings et `_source` sont non vides par
  # construction. Zéro = INVALIDE, jamais « rien à ventiler ».
  if [ "$DISK_VENT_POSTINGS" -le 0 ] || [ "$DISK_VENT_POSTINGS_FILES" -le 0 ]; then
    DISK_VENT_REASON="disk_ventilation_postings_zero"
    return 1
  fi
  if [ "$DISK_VENT_SOURCE" -le 0 ]; then
    DISK_VENT_REASON="disk_ventilation_source_zero"
    return 1
  fi
  case "$du_mib" in ''|*[!0-9]*)
    DISK_VENT_REASON="disk_ventilation_du_unreadable_${du_mib}"
    return 1;;
  esac
  # Réconciliation avec `du -sm` du MÊME volume : si la somme des composants ne
  # retrouve pas le total, une part du disque n'est attribuée à aucun levier et
  # la comparaison par composant serait fausse.
  total_mib=$(( DISK_VENT_TOTAL / 1024 / 1024 ))
  tolerance_mib=$(( du_mib * DISK_VENTILATION_TOLERANCE_PERCENT / 100 ))
  [ "$tolerance_mib" -ge "$DISK_VENTILATION_TOLERANCE_MIB" ] || tolerance_mib="$DISK_VENTILATION_TOLERANCE_MIB"
  gap_mib=$(( total_mib - du_mib )); [ "$gap_mib" -ge 0 ] || gap_mib=$(( -gap_mib ))
  if [ "$gap_mib" -gt "$tolerance_mib" ]; then
    DISK_VENT_REASON="disk_ventilation_sum_${total_mib}_vs_du_${du_mib}_gap_${gap_mib}_tolerance_${tolerance_mib}"
    return 1
  fi
  DISK_VENT_VALID=true
}
# ====================== fin ventilation disque par composant ==================

# ---- P2 : preuve du routage et statistiques par corps ----
# Cette jauge est publiée pendant l'indexation : elle doit donc être présente
# dès le contrôle index_ready, avant toute sonde.
p2_index_ready_metric_names=(
  surch_index_segment_count
)
p2_integrity_metric_names=(
  surch_postings_p2_integrity_bytes
  surch_postings_p2_integrity_pages
  surch_postings_p2_verified_bytes
  surch_postings_p2_hash_failures
  surch_postings_p2_fallbacks
  surch_postings_p2_fallback_fields
  surch_postings_p2_term_occurrences
  surch_postings_p2_blocks
  surch_postings_p2_fields
  surch_postings_p2_term_payload_bytes
  surch_postings_p2_csr_bytes
  surch_postings_p2_directory_bytes
)
p2_engine_memory_metric_names=(
  surch_index_postings_directory_bytes
  surch_index_total_bytes
  surch_jemalloc_allocated_bytes
  surch_jemalloc_active_bytes
  surch_jemalloc_resident_bytes
  surch_jemalloc_retained_bytes
)
if [ "$P2_MEASURE" = "1" ] && [ "$P2_VARIANT" = "C" ] && [ "$P2_REQUIRE_P3_INTEGRITY" = "1" ]; then
  # Chaque jauge P3 est obligatoire pour C. Une absence ne peut pas être
  # transformée en zéro : elle rend le run invalide avant toute conclusion.
  p2_index_ready_metric_names+=("${p2_integrity_metric_names[@]}")
fi

p2_cpu_stat(){
  # La sonde est hors du CPUSET moteur. Mesurer la ligne agrégée ``cpu``
  # dilue donc exactement le steal qui peut fausser les requêtes. On somme
  # uniquement les lignes cpuN du CPUSET effectivement attribué au moteur.
  awk -v selected="$CPUSET" '
    BEGIN {
      parts = split(selected, ranges, ",")
      for (i = 1; i <= parts; i++) {
        if (ranges[i] ~ /^[0-9]+$/) {
          first = ranges[i]; last = ranges[i]
        } else if (ranges[i] ~ /^[0-9]+-[0-9]+$/) {
          split(ranges[i], bounds, "-"); first = bounds[1]; last = bounds[2]
        } else {
          invalid = 1; continue
        }
        if (first < 0 || last < first) { invalid = 1; continue }
        for (cpu = first; cpu <= last; cpu++) selected_cpu[cpu] = 1
      }
      for (cpu in selected_cpu) expected++
      if (invalid || expected == 0) exit 1
    }
    $1 ~ /^cpu[0-9]+$/ {
      cpu = substr($1, 4)
      if (!(cpu in selected_cpu)) next
      if (NF < 9) { invalid = 1; next }
      for (i = 2; i <= NF; i++) {
        if ($i !~ /^[0-9]+$/) { invalid = 1; next }
        total += $i
      }
      steal += $9
      seen[cpu] = 1
    }
    END {
      for (cpu in selected_cpu) if (!(cpu in seen)) invalid = 1
      if (invalid || total <= 0) exit 1
      printf "%.0f %.0f", total, steal
    }
  ' /proc/stat
}

p2_cpu_steal_percent(){
  local before="$1"
  local after="$2"
  awk -v before="$before" -v after="$after" '
    BEGIN {
      split(before, b, " "); split(after, a, " ")
      total = a[1] - b[1]; steal = a[2] - b[2]
      if (total <= 0 || steal < 0) exit 1
      printf "%.6f", 100 * steal / total
    }
  '
}

p2_metric_present(){
  local metric="$1"
  local snapshot="$2"
  grep -Eq "^${metric}(\\{|[[:space:]])" "$snapshot"
}

p2_snapshot_metrics(){
  local base="$1"
  local out="$2"
  local phase="$3"
  local metric
  P2_METRICS_REASON=""
  if ! docker run --rm $AUXCAP --network "$NET" curlimages/curl:8.10.1 \
    --fail-with-body --silent --show-error "$base/_prometheus_metrics" > "$out"; then
    P2_METRICS_REASON="${phase}_prometheus_curl_failed"
    return 1
  fi
  for metric in "${p2_index_ready_metric_names[@]}"; do
    if ! p2_metric_present "$metric" "$out"; then
      P2_METRICS_REASON="${phase}_prometheus_metric_missing_${metric}"
      return 1
    fi
  done
}

p2_metric_value(){
  local metric="$1"
  local snapshot="$2"
  if ! p2_metric_present "$metric" "$snapshot"; then
    return 1
  fi
  awk -v metric="$metric" '
    function finite(value, rendered) {
      if (value !~ /^[-+]?([0-9]+(\.[0-9]*)?|\.[0-9]+)([eE][-+]?[0-9]+)?$/) return 0
      rendered = tolower(sprintf("%.17g", value + 0))
      return rendered != "inf" && rendered != "-inf" && rendered != "nan"
    }
    $0 ~ "^" metric "(\\{|[[:space:]])" {
      if (!finite($NF)) { invalid = 1; next }
      sum += $NF; found = 1
    }
    END {
      if (!found || invalid || !finite(sprintf("%.17g", sum))) exit 1
      printf "%.17g", sum
    }
  ' "$snapshot"
}

p2_proc_status_bytes(){
  local pid="$1"
  local key="$2"
  awk -v key="$key" '
    $1 == key ":" {
      if ($2 !~ /^[0-9]+$/) exit 1
      printf "%.0f", ($2 + 0) * 1024
      found = 1
      exit
    }
    END { exit !found }
  ' "/proc/$pid/status"
}

p2_cgroup_directory(){
  local cid="$1"
  local pid
  local path
  pid=$(docker inspect -f '{{.State.Pid}}' "$cid" 2>/dev/null) || return 1
  case "$pid" in ''|*[!0-9]*|0) return 1;; esac
  path=$(awk -F: '$1 == "0" && $2 == "" { print $3; exit }' "/proc/$pid/cgroup" 2>/dev/null) || return 1
  case "$path" in /*) ;; *) return 1;; esac
  [ -d "/sys/fs/cgroup$path" ] || return 1
  printf '%s' "/sys/fs/cgroup$path"
}

p2_cgroup_stat_value(){
  local file="$1"
  local key="$2"
  awk -v key="$key" '
    $1 == key {
      if ($2 !~ /^[0-9]+$/) exit 1
      print $2
      found = 1
      exit
    }
    END { exit !found }
  ' "$file"
}

p2_cgroup_io_json(){
  local file="$1"
  local json
  json=$(awk '
    BEGIN { printf "[" }
    function emit(device, metric, value) {
      if (first++) printf ","
      printf "{\"device\":\"%s\",\"metric\":\"%s\",\"value\":%s}", device, metric, value
    }
    $1 ~ /^[0-9]+:[0-9]+$/ {
      device = $1; seen = 1
      for (i = 2; i <= NF; i++) {
        if ($i !~ /^[[:alpha:]_]+=[0-9]+$/) { invalid = 1; continue }
        split($i, pair, "=")
        emit(device, pair[1], pair[2])
      }
      next
    }
    NF != 0 { invalid = 1 }
    END {
      if (invalid || !seen || !first) exit 1
      printf "]"
    }
  ' "$file") || return 1
  # Une sortie lexicalement produite par awk n'est jamais présumée JSON : le
  # parseur utilisé ensuite par --argjson doit l'accepter explicitement.
  jq -ce . <<< "$json"
}

p2_cgroup_io_delta_json(){
  local before="$1"
  local after="$2"
  awk '
    function read_sample(which, device, metric, value, pair, key) {
      device = $1
      if (device !~ /^[0-9]+:[0-9]+$/) { invalid = 1; return }
      for (i = 2; i <= NF; i++) {
        if ($i !~ /^[[:alpha:]_]+=[0-9]+$/) { invalid = 1; continue }
        split($i, pair, "="); metric = pair[1]; value = pair[2]
        key = device SUBSEP metric
        if (which == "before") before_value[key] = value
        else after_value[key] = value
      }
    }
    NR == FNR { if (NF != 0) { before_seen = 1; read_sample("before") }; next }
    { if (NF != 0) { after_seen = 1; read_sample("after") } }
    END {
      if (invalid || !before_seen || !after_seen) exit 1
      for (key in before_value) if (!(key in after_value)) invalid = 1
      for (key in after_value) if (!(key in before_value)) invalid = 1
      if (invalid) exit 1
      printf "["
      for (key in after_value) {
        split(key, parts, SUBSEP)
        delta = (after_value[key] + 0) - (before_value[key] + 0)
        if (delta < 0) exit 1
        if (emitted++) printf ","
        printf "{\"device\":\"%s\",\"metric\":\"%s\",\"delta\":%.0f}", parts[1], parts[2], delta
      }
      if (!emitted) exit 1
      printf "]"
    }
  ' "$before" "$after"
}

p2_psi_json(){
  local file="$1"
  awk '
    ($1 == "some" || $1 == "full") {
      scope = $1; seen[scope] = 1
      for (i = 2; i <= NF; i++) {
        if ($i !~ /^(avg10|avg60|avg300|total)=[0-9]+([.][0-9]+)?$/) { invalid = 1; continue }
        split($i, pair, "=")
        value[scope SUBSEP pair[1]] = pair[2]
      }
      next
    }
    NF != 0 { invalid = 1 }
    END {
      split("avg10 avg60 avg300 total", fields, " ")
      for (scope_index = 1; scope_index <= 2; scope_index++) {
        scope = scope_index == 1 ? "some" : "full"
        if (!(scope in seen)) invalid = 1
        for (field_index = 1; field_index <= 4; field_index++) if (!((scope SUBSEP fields[field_index]) in value)) invalid = 1
      }
      if (invalid) exit 1
      printf "{\"some\":{\"avg10\":%s,\"avg60\":%s,\"avg300\":%s,\"total\":%s},\"full\":{\"avg10\":%s,\"avg60\":%s,\"avg300\":%s,\"total\":%s}}", \
        value["some" SUBSEP "avg10"], value["some" SUBSEP "avg60"], value["some" SUBSEP "avg300"], value["some" SUBSEP "total"], \
        value["full" SUBSEP "avg10"], value["full" SUBSEP "avg60"], value["full" SUBSEP "avg300"], value["full" SUBSEP "total"]
    }
  ' "$file"
}

# Contrat de sortie : cette fonction NE DOIT PAS être appelée via une
# substitution de commande ($(...)) par son appelant, car un échec jq doit
# rester distinguable d'une métrique Prometheus réellement absente. Le
# résultat est publié dans la globale P2_METRIC_BUNDLE_JSON (succès) et la
# cause d'échec dans P2_METRIC_BUNDLE_REASON (échec) : un $(...) autour de
# l'appel forkerait un sous-shell et ces globales ne survivraient pas au
# retour, comme un tour précédent l'a appris à ses dépens (jq: $directory is
# not defined rendu indiscernable d'une jauge manquante).
p2_metric_bundle_json(){
  local snapshot="$1"
  local postings_directory
  local total_bytes
  local allocated
  local active
  local resident
  local retained
  local integrity='null'
  local jq_err_file
  P2_METRIC_BUNDLE_JSON=""
  P2_METRIC_BUNDLE_REASON=""
  postings_directory=$(p2_metric_value surch_index_postings_directory_bytes "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_index_postings_directory_bytes"; return 1; }
  total_bytes=$(p2_metric_value surch_index_total_bytes "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_index_total_bytes"; return 1; }
  allocated=$(p2_metric_value surch_jemalloc_allocated_bytes "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_jemalloc_allocated_bytes"; return 1; }
  active=$(p2_metric_value surch_jemalloc_active_bytes "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_jemalloc_active_bytes"; return 1; }
  resident=$(p2_metric_value surch_jemalloc_resident_bytes "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_jemalloc_resident_bytes"; return 1; }
  retained=$(p2_metric_value surch_jemalloc_retained_bytes "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_jemalloc_retained_bytes"; return 1; }
  if [ "$P2_VARIANT" = "C" ] && [ "$P2_REQUIRE_P3_INTEGRITY" = "1" ]; then
    local bytes
    local pages
    local verified
    local hash_failures
    local fallbacks
    local fallback_fields
    local occurrences
    local blocks
    local fields
    local payload
    local csr
    local directory
    bytes=$(p2_metric_value surch_postings_p2_integrity_bytes "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_postings_p2_integrity_bytes"; return 1; }
    pages=$(p2_metric_value surch_postings_p2_integrity_pages "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_postings_p2_integrity_pages"; return 1; }
    verified=$(p2_metric_value surch_postings_p2_verified_bytes "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_postings_p2_verified_bytes"; return 1; }
    hash_failures=$(p2_metric_value surch_postings_p2_hash_failures "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_postings_p2_hash_failures"; return 1; }
    fallbacks=$(p2_metric_value surch_postings_p2_fallbacks "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_postings_p2_fallbacks"; return 1; }
    fallback_fields=$(p2_metric_value surch_postings_p2_fallback_fields "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_postings_p2_fallback_fields"; return 1; }
    occurrences=$(p2_metric_value surch_postings_p2_term_occurrences "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_postings_p2_term_occurrences"; return 1; }
    blocks=$(p2_metric_value surch_postings_p2_blocks "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_postings_p2_blocks"; return 1; }
    fields=$(p2_metric_value surch_postings_p2_fields "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_postings_p2_fields"; return 1; }
    payload=$(p2_metric_value surch_postings_p2_term_payload_bytes "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_postings_p2_term_payload_bytes"; return 1; }
    csr=$(p2_metric_value surch_postings_p2_csr_bytes "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_postings_p2_csr_bytes"; return 1; }
    directory=$(p2_metric_value surch_postings_p2_directory_bytes "$snapshot") || { P2_METRIC_BUNDLE_REASON="prometheus_metric_missing_surch_postings_p2_directory_bytes"; return 1; }
    jq_err_file="$OUT_DIR/.p2_jq_stderr.$$"
    if ! integrity=$(jq -cn \
      --argjson bytes "$bytes" --argjson pages "$pages" --argjson verified_bytes "$verified" \
      --argjson hash_failures "$hash_failures" --argjson fallbacks "$fallbacks" --argjson fallback_fields "$fallback_fields" \
      --argjson term_occurrences "$occurrences" --argjson blocks "$blocks" --argjson fields "$fields" \
      --argjson term_payload_bytes "$payload" --argjson csr_bytes "$csr" --argjson directory_bytes "$directory" \
      '{bytes:$bytes,pages:$pages,verified_bytes:$verified_bytes,hash_failures:$hash_failures,fallbacks:$fallbacks,fallback_fields:$fallback_fields,term_occurrences:$term_occurrences,blocks:$blocks,fields:$fields,term_payload_bytes:$term_payload_bytes,csr_bytes:$csr_bytes,directory_bytes:$directory_bytes}' \
      2>"$jq_err_file"); then
      err "p2_metric_bundle_json : jq a échoué en construisant p3_integrity (bug de construction, pas une métrique manquante) : $(cat "$jq_err_file" 2>/dev/null)"
      rm -f "$jq_err_file"
      P2_METRIC_BUNDLE_REASON="prometheus_bundle_jq_error"
      return 1
    fi
    rm -f "$jq_err_file"
  fi
  jq_err_file="$OUT_DIR/.p2_jq_stderr.$$"
  if ! P2_METRIC_BUNDLE_JSON=$(jq -cn \
    --argjson postings_directory_bytes "$postings_directory" --argjson total_bytes "$total_bytes" \
    --argjson allocated "$allocated" --argjson active "$active" --argjson resident "$resident" --argjson retained "$retained" \
    --argjson integrity "$integrity" \
    '{index:{postings_directory_bytes:$postings_directory_bytes,total_bytes:$total_bytes},jemalloc:{allocated:$allocated,active:$active,resident:$resident,retained:$retained},p3_integrity:$integrity}' \
    2>"$jq_err_file"); then
    err "p2_metric_bundle_json : jq a échoué en construisant le bundle métrique (bug de construction, pas une métrique manquante) : $(cat "$jq_err_file" 2>/dev/null)"
    rm -f "$jq_err_file"
    P2_METRIC_BUNDLE_REASON="prometheus_bundle_jq_error"
    return 1
  fi
  rm -f "$jq_err_file"
}

# Chaque ligne est un état instantané complet. Les lignes `after` portent en
# plus le delta io.stat depuis le `before` homologue, sans calculer un faux zéro
# lorsqu'une métrique ou un fichier cgroup est absent.
p2_capture_telemetry(){
  local cid="$1"
  local phase="$2"
  local boundary="$3"
  local snapshot="$4"
  local before_io="${5:-}"
  local pid
  local cgroup
  local io_file
  local metric_json
  local rss
  local rss_anon
  local vmhwm
  local memory_current
  local mem_anon
  local mem_file
  local refault
  local activate
  local pgmajfault
  local cpu_file
  local nr_throttled
  local throttled_usec
  local memory_psi
  local io_psi
  local io_json
  local io_delta='null'
  P2_METRICS_REASON=""
  pid=$(docker inspect -f '{{.State.Pid}}' "$cid" 2>/dev/null) || { P2_METRICS_REASON="${phase}_${boundary}_pid_unreadable"; return 1; }
  case "$pid" in ''|*[!0-9]*|0) P2_METRICS_REASON="${phase}_${boundary}_pid_invalid"; return 1;; esac
  cgroup=$(p2_cgroup_directory "$cid") || { P2_METRICS_REASON="${phase}_${boundary}_cgroup_unreadable"; return 1; }
  [ -r "$cgroup/memory.current" ] && [ -r "$cgroup/memory.stat" ] && [ -r "$cgroup/io.stat" ] \
    && [ -r "$cgroup/memory.pressure" ] && [ -r "$cgroup/io.pressure" ] && [ -r "$cgroup/cpu.stat" ] || {
      P2_METRICS_REASON="${phase}_${boundary}_cgroup_metric_missing"; return 1;
    }
  io_file="$OUT_DIR/$ENGINE.p2.cgroup.${phase}.${boundary}.io.stat"
  cat "$cgroup/io.stat" > "$io_file" || { P2_METRICS_REASON="${phase}_${boundary}_io_stat_unreadable"; return 1; }
  if ! p2_metric_bundle_json "$snapshot"; then
    P2_METRICS_REASON="${phase}_${boundary}_${P2_METRIC_BUNDLE_REASON:-prometheus_metric_missing}"
    return 1
  fi
  metric_json="$P2_METRIC_BUNDLE_JSON"
  rss=$(p2_proc_status_bytes "$pid" VmRSS) || { P2_METRICS_REASON="${phase}_${boundary}_rss_missing"; return 1; }
  rss_anon=$(p2_proc_status_bytes "$pid" RssAnon) || { P2_METRICS_REASON="${phase}_${boundary}_rssanon_missing"; return 1; }
  vmhwm=$(p2_proc_status_bytes "$pid" VmHWM) || { P2_METRICS_REASON="${phase}_${boundary}_vmhwm_missing"; return 1; }
  memory_current=$(cat "$cgroup/memory.current")
  case "$memory_current" in ''|*[!0-9]*) P2_METRICS_REASON="${phase}_${boundary}_memory_current_invalid"; return 1;; esac
  mem_anon=$(p2_cgroup_stat_value "$cgroup/memory.stat" anon) || { P2_METRICS_REASON="${phase}_${boundary}_memory_stat_anon_missing"; return 1; }
  mem_file=$(p2_cgroup_stat_value "$cgroup/memory.stat" file) || { P2_METRICS_REASON="${phase}_${boundary}_memory_stat_file_missing"; return 1; }
  refault=$(p2_cgroup_stat_value "$cgroup/memory.stat" workingset_refault_file) || { P2_METRICS_REASON="${phase}_${boundary}_memory_stat_refault_missing"; return 1; }
  activate=$(p2_cgroup_stat_value "$cgroup/memory.stat" workingset_activate_file) || { P2_METRICS_REASON="${phase}_${boundary}_memory_stat_activate_missing"; return 1; }
  pgmajfault=$(p2_cgroup_stat_value "$cgroup/memory.stat" pgmajfault) || { P2_METRICS_REASON="${phase}_${boundary}_memory_stat_pgmajfault_missing"; return 1; }
  nr_throttled=$(p2_cgroup_stat_value "$cgroup/cpu.stat" nr_throttled) || { P2_METRICS_REASON="${phase}_${boundary}_cpu_stat_nr_throttled_missing"; return 1; }
  throttled_usec=$(p2_cgroup_stat_value "$cgroup/cpu.stat" throttled_usec) || { P2_METRICS_REASON="${phase}_${boundary}_cpu_stat_throttled_usec_missing"; return 1; }
  memory_psi=$(p2_psi_json "$cgroup/memory.pressure") || { P2_METRICS_REASON="${phase}_${boundary}_memory_psi_missing"; return 1; }
  io_psi=$(p2_psi_json "$cgroup/io.pressure") || { P2_METRICS_REASON="${phase}_${boundary}_io_psi_missing"; return 1; }
  io_json=$(p2_cgroup_io_json "$io_file") || { P2_METRICS_REASON="${phase}_${boundary}_io_stat_invalid"; return 1; }
  if [ -n "$before_io" ]; then
    io_delta=$(p2_cgroup_io_delta_json "$before_io" "$io_file") || { P2_METRICS_REASON="${phase}_${boundary}_io_stat_delta_invalid"; return 1; }
  fi
  jq -cn \
    --arg execution_id "$P2_EXECUTION_ID" --arg phase "$phase" --arg boundary "$boundary" --arg snapshot "$snapshot" --arg cgroup "$cgroup" --arg io_file "$io_file" \
    --argjson metrics "$metric_json" --argjson rss "$rss" --argjson rss_anon "$rss_anon" --argjson vmhwm "$vmhwm" \
    --argjson memory_current "$memory_current" --argjson mem_anon "$mem_anon" --argjson mem_file "$mem_file" \
    --argjson refault "$refault" --argjson activate "$activate" --argjson pgmajfault "$pgmajfault" \
    --argjson nr_throttled "$nr_throttled" --argjson throttled_usec "$throttled_usec" \
    --argjson memory_psi "$memory_psi" --argjson io_psi "$io_psi" --argjson io_stat "$io_json" --argjson io_delta "$io_delta" \
    '{execution_id:$execution_id,phase:$phase,boundary:$boundary,prometheus_snapshot:$snapshot,metrics:$metrics,process:{rss_bytes:$rss,rss_anon_bytes:$rss_anon,vmhwm_bytes:$vmhwm},cgroup:{path:$cgroup,memory_current:$memory_current,memory_stat:{anon:$mem_anon,file:$mem_file,workingset_refault_file:$refault,workingset_activate_file:$activate,pgmajfault:$pgmajfault},io_stat_file:$io_file,io_stat:$io_stat,io_stat_delta_from_before:$io_delta,memory_psi:$memory_psi,io_psi:$io_psi,cpu_stat:{nr_throttled:$nr_throttled,throttled_usec:$throttled_usec}}}' \
    >> "$P2_TELEMETRY_JSONL" || { P2_METRICS_REASON="${phase}_${boundary}_telemetry_json_write_failed"; return 1; }
}

# Le recorder Prometheus crée une série de compteur lors de son premier
# increment. Avant la première requête bool.must, les compteurs de route et de
# blocs peuvent donc être absents des deux images sans signaler une anomalie.
# Pour calculer le premier delta, cette absence représente le zéro initial ;
# p2_write_phase_status exige ensuite, en fin de phase bool, la série attendue
# et sa valeur de routage exacte. Ainsi le protocole reste fail-closed sans
# demander à l'image A figée d'initialiser artificiellement ses compteurs.
p2_counter_value(){
  local metric="$1"
  local snapshot="$2"
  if ! p2_metric_present "$metric" "$snapshot"; then
    printf '0'
    return 0
  fi
  p2_metric_value "$metric" "$snapshot"
}

p2_number_equal(){ awk -v left="$1" -v right="$2" 'BEGIN { exit !((left + 0) == (right + 0)) }'; }
p2_number_le(){ awk -v left="$1" -v right="$2" 'BEGIN { exit !((left + 0) <= (right + 0)) }'; }

# ============== C2 : preuve d'activation du chemin streamé (besoin 2) ==========
# Rappel du piège maison : `p2_counter_value` rend « 0 » quand la SÉRIE est
# absente (compteur Prometheus jamais incrémenté). Ce zéro est légitime AVANT la
# première requête, mais après une phase qui devait streamer il est la signature
# EXACTE du déclin silencieux. La présence de la série est donc exigée
# SÉPARÉMENT, et une absence n'est jamais convertie en succès.
#
# Contrat de sortie : comme `p2_metric_bundle_json`, cette fonction publie ses
# résultats dans des globales et NE DOIT PAS être appelée sous $(...) — un
# sous-shell perdrait la raison d'échec et la rendrait indiscernable d'un
# compteur réellement absent.
c2_expected_stream_delta(){
  local match_requests="$1"
  case "$SURCH_C2_STREAM_EXPECT" in
    stream) printf '%s' "$match_requests" ;;
    reference) printf '0' ;;
    *) return 1 ;;
  esac
}

# Attente EXACTE : `delta == match_requests` (mode stream) ou `delta == 0`
# (mode reference). Réservée aux phases dont chaque corps `match` est prouvé
# mono-token par le protocole (phases P2, sonde fixe).
c2_stream_phase_verdict(){
  local before="$1"
  local after="$2"
  local match_requests="$3"
  local expected
  C2_STREAM_BEFORE=""
  C2_STREAM_AFTER=""
  C2_STREAM_DELTA=""
  C2_STREAM_EXPECTED=""
  C2_STREAM_PRESENT_AFTER=false
  C2_STREAM_REASON=""
  if [ "$SURCH_C2_STREAM_EXPECT" = "off" ]; then
    C2_STREAM_REASON="c2_stream_expectation_off"
    return 1
  fi
  C2_STREAM_BEFORE=$(p2_counter_value "$SURCH_C2_STREAM_METRIC" "$before") || {
    C2_STREAM_REASON="c2_stream_counter_before_unreadable"; return 1;
  }
  C2_STREAM_AFTER=$(p2_counter_value "$SURCH_C2_STREAM_METRIC" "$after") || {
    C2_STREAM_REASON="c2_stream_counter_after_unreadable"; return 1;
  }
  if p2_metric_present "$SURCH_C2_STREAM_METRIC" "$after"; then
    C2_STREAM_PRESENT_AFTER=true
  fi
  C2_STREAM_DELTA=$(awk -v a="$C2_STREAM_AFTER" -v b="$C2_STREAM_BEFORE" 'BEGIN { printf "%.17g", a - b }')
  expected=$(c2_expected_stream_delta "$match_requests") || {
    C2_STREAM_REASON="c2_stream_expectation_undeclared"; return 1;
  }
  C2_STREAM_EXPECTED="$expected"
  if [ "$SURCH_C2_STREAM_EXPECT" = "stream" ] && [ "$match_requests" -gt 0 ] \
     && [ "$C2_STREAM_PRESENT_AFTER" != true ]; then
    C2_STREAM_REASON="c2_stream_metric_absent_after_${match_requests}_match_requests"
    return 1
  fi
  if ! p2_number_equal "$C2_STREAM_DELTA" "$expected"; then
    C2_STREAM_REASON="c2_stream_delta_${C2_STREAM_DELTA}_expected_${expected}"
    return 1
  fi
}

# Attente ENCADRÉE : `mono_lower_bound <= delta <= match_requests` (mode stream)
# ou `delta == 0` (mode reference). Réservée aux phases dont les corps `match`
# viennent du corpus brut, où la proportion réellement mono-token n'est pas
# connue exactement (cf. `probe_mono_token_match_count`). L'encadrement reste
# fail-closed : un déclin global donne delta = 0 < borne basse, donc INVALIDE.
c2_stream_phase_verdict_bounded(){
  local before="$1"
  local after="$2"
  local match_requests="$3"
  local mono_lower_bound="$4"
  C2_STREAM_BEFORE=""
  C2_STREAM_AFTER=""
  C2_STREAM_DELTA=""
  C2_STREAM_EXPECTED=""
  C2_STREAM_PRESENT_AFTER=false
  C2_STREAM_REASON=""
  if [ "$SURCH_C2_STREAM_EXPECT" = "off" ]; then
    C2_STREAM_REASON="c2_stream_expectation_off"
    return 1
  fi
  C2_STREAM_BEFORE=$(p2_counter_value "$SURCH_C2_STREAM_METRIC" "$before") || {
    C2_STREAM_REASON="c2_stream_counter_before_unreadable"; return 1;
  }
  C2_STREAM_AFTER=$(p2_counter_value "$SURCH_C2_STREAM_METRIC" "$after") || {
    C2_STREAM_REASON="c2_stream_counter_after_unreadable"; return 1;
  }
  if p2_metric_present "$SURCH_C2_STREAM_METRIC" "$after"; then
    C2_STREAM_PRESENT_AFTER=true
  fi
  C2_STREAM_DELTA=$(awk -v a="$C2_STREAM_AFTER" -v b="$C2_STREAM_BEFORE" 'BEGIN { printf "%.17g", a - b }')
  if [ "$SURCH_C2_STREAM_EXPECT" = "reference" ]; then
    C2_STREAM_EXPECTED="0"
    if p2_number_equal "$C2_STREAM_DELTA" 0; then
      return 0
    fi
    C2_STREAM_REASON="c2_stream_delta_${C2_STREAM_DELTA}_expected_0"
    return 1
  fi
  C2_STREAM_EXPECTED="[${mono_lower_bound};${match_requests}]"
  if [ "$mono_lower_bound" -gt 0 ] && [ "$C2_STREAM_PRESENT_AFTER" != true ]; then
    C2_STREAM_REASON="c2_stream_metric_absent_after_${mono_lower_bound}_mono_token_match_requests"
    return 1
  fi
  if ! p2_number_le "$mono_lower_bound" "$C2_STREAM_DELTA" \
     || ! p2_number_le "$C2_STREAM_DELTA" "$match_requests"; then
    C2_STREAM_REASON="c2_stream_delta_${C2_STREAM_DELTA}_outside_${mono_lower_bound}_${match_requests}"
    return 1
  fi
}
# =========================== fin preuve C2 ====================================

# ============== C1 : élagage et terminaison anticipée (compteurs réels) ========
# Un compteur ATTENDU mais ABSENT doit produire une invalidité NOMMÉE, jamais un
# zéro. Le harnais n'a jamais scrapé C1 : les quatre noms circulaient dans les
# briefs de campagne, dont deux inexistants dans le moteur, et la lecture était
# manuelle sur les fichiers `.prom`. Un nom faux lu par `p2_counter_value`
# aurait rendu « 0 » — un vert gratuit. Ici, `absent` est un statut, la valeur
# publiée est `null`, et jamais 0.
#
# Contrat de sortie : globales C1_METRIC_*, ne pas appeler sous $(...).
c1_metric_status(){
  local metric="$1"
  local before="$2"
  local after="$3"
  local value
  local base
  C1_METRIC_NAME="$metric"
  C1_METRIC_PRESENT_BEFORE=false
  C1_METRIC_PRESENT_AFTER=false
  C1_METRIC_VALUE_BEFORE="null"
  C1_METRIC_VALUE_AFTER="null"
  C1_METRIC_DELTA="null"
  C1_METRIC_STATUS="absent"
  C1_METRIC_REASON=""
  if p2_metric_present "$metric" "$before"; then
    value=$(p2_metric_value "$metric" "$before") || {
      C1_METRIC_STATUS="unreadable"
      C1_METRIC_REASON="c1_metric_unreadable_before_$metric"
      return 1
    }
    C1_METRIC_PRESENT_BEFORE=true
    C1_METRIC_VALUE_BEFORE="$value"
  fi
  if ! p2_metric_present "$metric" "$after"; then
    # Série jamais créée côté moteur : compteur jamais incrémenté OU nom faux.
    # Les deux cas sont des ABSENCES, pas des zéros mesurés.
    C1_METRIC_STATUS="absent"
    C1_METRIC_REASON="c1_metric_absent_after_$metric"
    return 1
  fi
  value=$(p2_metric_value "$metric" "$after") || {
    C1_METRIC_STATUS="unreadable"
    C1_METRIC_REASON="c1_metric_unreadable_after_$metric"
    return 1
  }
  C1_METRIC_PRESENT_AFTER=true
  C1_METRIC_VALUE_AFTER="$value"
  base=0
  [ "$C1_METRIC_PRESENT_BEFORE" = true ] && base="$C1_METRIC_VALUE_BEFORE"
  C1_METRIC_DELTA=$(awk -v a="$C1_METRIC_VALUE_AFTER" -v b="$base" 'BEGIN { printf "%.17g", a - b }')
  if p2_number_equal "$C1_METRIC_DELTA" 0; then
    # Compteur présent mais immobile : c'est une OBSERVATION (le smoke 1,36 M en
    # a produit une entre `random` et `no_source`), pas une erreur de harnais.
    C1_METRIC_STATUS="flat"
    return 0
  fi
  if p2_number_le "$C1_METRIC_DELTA" 0; then
    C1_METRIC_STATUS="decreased"
    C1_METRIC_REASON="c1_metric_decreased_$metric"
    return 1
  fi
  C1_METRIC_STATUS="increased"
}

# Publie une ligne JSONL par compteur et par phase, et n'invalide QUE sous
# SURCH_C1_EXPECT=require, sur les compteurs déclarés requis.
# Contrat de sortie : globales C1_ACTIVATION_RUN_*, ne pas appeler sous $(...).
c1_phase_record(){
  local phase="$1"
  local before="$2"
  local after="$3"
  local class
  local list
  local metric
  local valid=true
  for class in required optional; do
    case "$class" in
      required) list="$SURCH_C1_METRICS_REQUIRED" ;;
      *) list="$SURCH_C1_METRICS_OPTIONAL" ;;
    esac
    # Découpage voulu sur les espaces : la liste de compteurs n'est pas un mot.
    # shellcheck disable=SC2086
    for metric in $list; do
      c1_metric_status "$metric" "$before" "$after" || true
      printf '{"engine":"%s","phase":"%s","expect":"%s","class":"%s","metric":"%s","present_before":%s,"present_after":%s,"value_before":%s,"value_after":%s,"delta":%s,"status":"%s","reason":%s}\n' \
        "$ENGINE" "$phase" "$SURCH_C1_EXPECT" "$class" "$metric" \
        "$C1_METRIC_PRESENT_BEFORE" "$C1_METRIC_PRESENT_AFTER" \
        "$C1_METRIC_VALUE_BEFORE" "$C1_METRIC_VALUE_AFTER" "$C1_METRIC_DELTA" \
        "$C1_METRIC_STATUS" \
        "$( [ -n "$C1_METRIC_REASON" ] && printf '"%s"' "$C1_METRIC_REASON" || printf 'null' )" \
        >> "$C1_ACTIVATION_JSONL"
      if [ "$class" = "required" ] && [ "$SURCH_C1_EXPECT" = "require" ]; then
        case "$C1_METRIC_STATUS" in
          absent|unreadable|decreased)
            valid=false
            C1_ACTIVATION_RUN_VALID=false
            C1_ACTIVATION_RUN_REASON="${C1_METRIC_REASON:-c1_metric_invalid_$metric}_phase_$phase"
            ;;
        esac
      fi
    done
  done
  [ "$valid" = true ]
}
# =========================== fin preuve C1 ====================================

p2_segment_value_valid(){
  local value="$1"
  case "$P2_SEGMENT_GATE" in
    exact) p2_number_equal "$value" "$P2_REQUIRED_SEGMENTS" ;;
    minimum) p2_number_le "$P2_REQUIRED_SEGMENTS" "$value" ;;
    *) return 1 ;;
  esac
}

p2_write_phase_status(){
  local phase="$1"
  local bool_requests="$2"
  local match_requests="$3"
  local before="$4"
  local after="$5"
  local cpu_steal_percent="$6"
  local cpu_steal_within_limit="$7"
  local cpu_steal_reason="$8"
  local direct_before
  local generic_before
  local read_before
  local total_before
  local segments_before
  local direct_after
  local generic_after
  local read_after
  local total_after
  local segments_after
  local integrity_bytes_before
  local integrity_hash_failures_before
  local integrity_fallbacks_before
  local integrity_fallback_fields_before
  local integrity_verified_bytes_before
  local integrity_bytes_after
  local integrity_hash_failures_after
  local integrity_fallbacks_after
  local integrity_fallback_fields_after
  local integrity_verified_bytes_after
  local direct_delta
  local generic_delta
  local read_delta
  local total_delta
  local segment_delta
  local ratio="null"
  local blocks_metrics_emitted=false
  local blocks_ratio_target_pass="null"
  local blocks_ratio_verdict="not_applicable"
  local integrity_required=false
  local c2_checked=false
  local c2_before="null"
  local c2_after="null"
  local c2_delta="null"
  local c2_expected="null"
  local c2_present_after=false
  local valid=true
  local reason=""
  direct_before=$(p2_counter_value surch_bool_direct_must_fused_total "$before") || valid=false
  generic_before=$(p2_counter_value surch_dbg_generic_total "$before") || valid=false
  read_before=$(p2_counter_value surch_postings_disk_blocks_read_total "$before") || valid=false
  total_before=$(p2_counter_value surch_postings_disk_blocks_total "$before") || valid=false
  segments_before=$(p2_metric_value surch_index_segment_count "$before") || valid=false
  direct_after=$(p2_counter_value surch_bool_direct_must_fused_total "$after") || valid=false
  generic_after=$(p2_counter_value surch_dbg_generic_total "$after") || valid=false
  read_after=$(p2_counter_value surch_postings_disk_blocks_read_total "$after") || valid=false
  total_after=$(p2_counter_value surch_postings_disk_blocks_total "$after") || valid=false
  segments_after=$(p2_metric_value surch_index_segment_count "$after") || valid=false
  if [ "$P2_VARIANT" = "C" ] && [ "$P2_REQUIRE_P3_INTEGRITY" = "1" ]; then
    integrity_required=true
    integrity_bytes_before=$(p2_metric_value surch_postings_p2_integrity_bytes "$before") || valid=false
    integrity_hash_failures_before=$(p2_metric_value surch_postings_p2_hash_failures "$before") || valid=false
    integrity_fallbacks_before=$(p2_metric_value surch_postings_p2_fallbacks "$before") || valid=false
    integrity_fallback_fields_before=$(p2_metric_value surch_postings_p2_fallback_fields "$before") || valid=false
    integrity_verified_bytes_before=$(p2_metric_value surch_postings_p2_verified_bytes "$before") || valid=false
    integrity_bytes_after=$(p2_metric_value surch_postings_p2_integrity_bytes "$after") || valid=false
    integrity_hash_failures_after=$(p2_metric_value surch_postings_p2_hash_failures "$after") || valid=false
    integrity_fallbacks_after=$(p2_metric_value surch_postings_p2_fallbacks "$after") || valid=false
    integrity_fallback_fields_after=$(p2_metric_value surch_postings_p2_fallback_fields "$after") || valid=false
    integrity_verified_bytes_after=$(p2_metric_value surch_postings_p2_verified_bytes "$after") || valid=false
  fi
  if [ "$valid" != true ]; then
    reason="metric_value_unreadable"
  else
    if p2_metric_present surch_postings_disk_blocks_read_total "$after" \
       && p2_metric_present surch_postings_disk_blocks_total "$after"; then
      blocks_metrics_emitted=true
    fi
    direct_delta=$(awk -v a="$direct_after" -v b="$direct_before" 'BEGIN { printf "%.17g", a - b }')
    generic_delta=$(awk -v a="$generic_after" -v b="$generic_before" 'BEGIN { printf "%.17g", a - b }')
    read_delta=$(awk -v a="$read_after" -v b="$read_before" 'BEGIN { printf "%.17g", a - b }')
    total_delta=$(awk -v a="$total_after" -v b="$total_before" 'BEGIN { printf "%.17g", a - b }')
    segment_delta=$(awk -v a="$segments_after" -v b="$segments_before" 'BEGIN { printf "%.17g", a - b }')
    if ! p2_segment_value_valid "$segments_before" || ! p2_segment_value_valid "$segments_after"; then
      valid=false; reason="segment_count_${segments_before}_to_${segments_after}_invalid"
    elif [ "$integrity_required" = true ] && { ! p2_number_le "$integrity_bytes_before" "$P2_INTEGRITY_MAX_BYTES" || ! p2_number_le "$integrity_bytes_after" "$P2_INTEGRITY_MAX_BYTES"; }; then
      valid=false; reason="p3_integrity_bytes_above_${P2_INTEGRITY_MAX_BYTES}"
    elif [ "$integrity_required" = true ] && ! awk -v before="$integrity_bytes_before" -v after="$integrity_bytes_after" 'BEGIN { exit !((before + 0) > 0 && (after + 0) > 0) }'; then
      valid=false; reason="p3_integrity_bytes_non_positive"
    elif [ "$integrity_required" = true ] && { ! p2_number_equal "$integrity_hash_failures_before" 0 || ! p2_number_equal "$integrity_hash_failures_after" 0; }; then
      valid=false; reason="p3_hash_failures_nonzero"
    elif [ "$integrity_required" = true ] && { ! p2_number_equal "$integrity_fallbacks_before" 0 || ! p2_number_equal "$integrity_fallbacks_after" 0; }; then
      valid=false; reason="p3_fallbacks_nonzero"
    elif [ "$integrity_required" = true ] && { ! p2_number_equal "$integrity_fallback_fields_before" 0 || ! p2_number_equal "$integrity_fallback_fields_after" 0; }; then
      valid=false; reason="p3_fallback_fields_nonzero"
    elif [ "$P2_VARIANT" = "A" ]; then
      if ! p2_number_equal "$direct_delta" 0 || ! p2_number_equal "$generic_delta" "$bool_requests"; then
        valid=false; reason="route_A_direct_${direct_delta}_generic_${generic_delta}_expected_0_${bool_requests}"
      elif [ "$bool_requests" -gt 0 ] \
        && ! p2_metric_present surch_dbg_generic_total "$after"; then
        valid=false; reason="route_A_generic_metric_missing_after_bool"
      fi
    elif ! p2_number_equal "$direct_delta" "$bool_requests" || ! p2_number_equal "$generic_delta" 0; then
      valid=false; reason="route_P2_direct_${direct_delta}_generic_${generic_delta}_expected_${bool_requests}_0"
    elif [ "$bool_requests" -gt 0 ] \
      && ! p2_metric_present surch_bool_direct_must_fused_total "$after"; then
      valid=false; reason="route_P2_direct_metric_missing_after_bool"
    fi
    # Une phase sans bool doit être neutre pour chaque compteur P2. C'est le
    # garde-fou causal du témoin autonome : un match ne peut pas emprunter le
    # chemin bool, ni authentifier une page P3 à la place de la phase bool.
    if [ "$valid" = true ] && [ "$bool_requests" -eq 0 ]; then
      if ! p2_number_equal "$direct_delta" 0 || ! p2_number_equal "$generic_delta" 0 \
         || ! p2_number_equal "$read_delta" 0 || ! p2_number_equal "$total_delta" 0; then
        valid=false; reason="match_phase_p2_routing_nonzero_direct_${direct_delta}_generic_${generic_delta}_read_${read_delta}_total_${total_delta}"
      elif [ "$integrity_required" = true ] && ! p2_number_equal "$integrity_verified_bytes_before" "$integrity_verified_bytes_after"; then
        valid=false; reason="p3_verified_bytes_changed_during_match_control"
      fi
    fi
    if [ "$valid" = true ] && [ "$P2_VARIANT" != "A" ]; then
      if [ "$bool_requests" -gt 0 ] && [ "$blocks_metrics_emitted" != true ]; then
        valid=false; reason="blocks_P2_metrics_missing_after_phase"
      elif [ "$bool_requests" -gt 0 ] && { ! p2_number_le 1 "$total_delta" || ! p2_number_le 0 "$read_delta"; }; then
        valid=false; reason="blocks_P2_non_positive_read_${read_delta}_total_${total_delta}"
      elif [ "$bool_requests" -gt 0 ]; then
        if [ "$integrity_required" = true ] && ! awk -v before="$integrity_verified_bytes_before" -v after="$integrity_verified_bytes_after" 'BEGIN { exit !((after + 0) > (before + 0)) }'; then
          valid=false; reason="p3_verified_bytes_not_increasing"
        fi
        ratio=$(awk -v read="$read_delta" -v total="$total_delta" 'BEGIN { printf "%.9f", read / total }')
        if ! p2_number_le "$ratio" 0.25; then
          blocks_ratio_target_pass=false; blocks_ratio_verdict="fail"
        else
          blocks_ratio_target_pass=true; blocks_ratio_verdict="pass"
        fi
      fi
    fi
    # Preuve d'activation du chantier C2 (besoin 2). Chaque corps `match` du
    # protocole P2 est prouvé mono-token ASCII par `p2_validate_*` : l'attente
    # est donc EXACTE, et un déclin silencieux rend la phase INVALIDE — jamais
    # performante. Une phase bool doit, symétriquement, ne rien streamer.
    if [ "$valid" = true ] && [ "$SURCH_C2_STREAM_EXPECT" != "off" ]; then
      c2_checked=true
      if ! c2_stream_phase_verdict "$before" "$after" "$match_requests"; then
        valid=false; reason="${C2_STREAM_REASON:-c2_stream_invalid}"
      fi
      c2_before="${C2_STREAM_BEFORE:-null}"
      c2_after="${C2_STREAM_AFTER:-null}"
      c2_delta="${C2_STREAM_DELTA:-null}"
      c2_expected="${C2_STREAM_EXPECTED:-null}"
      c2_present_after="${C2_STREAM_PRESENT_AFTER:-false}"
    fi
  fi
  P2_PHASE_VALID="$valid"
  P2_PHASE_REASON="$reason"
  # Le ratio de blocs qualifie l'effet du saut P2, pas la comparabilité de la
  # mesure : routage, corps, segments et réponses restent déjà fail-closed.
  # Un ratio hors cible est donc enregistré comme ÉCHEC P2 exploitable plutôt
  # que de transformer la phase A/B correcte en mesure invalide.
  printf '{"execution_id":"%s","phase":"%s","variant":"%s","bool_requests":%s,"match_requests":%s,"request_cache":false,"hits_total_positive":true,"valid":%s,"reason":%s,"cpu_steal_percent":%s,"cpu_steal_limit_percent":%s,"cpu_steal_within_limit":%s,"cpu_steal_reason":%s,"blocks_metrics_emitted":%s,"blocks_read_over_total":%s,"blocks_ratio_target":0.25,"blocks_ratio_target_pass":%s,"blocks_ratio_verdict":"%s","metrics":{"direct":{"before":%s,"after":%s,"delta":%s},"generic":{"before":%s,"after":%s,"delta":%s},"blocks_read":{"before":%s,"after":%s,"delta":%s},"blocks_total":{"before":%s,"after":%s,"delta":%s},"segments":{"before":%s,"after":%s,"delta":%s}},"integrity":{"required":%s,"bytes":{"before":%s,"after":%s},"hash_failures":{"before":%s,"after":%s},"fallbacks":{"before":%s,"after":%s},"fallback_fields":{"before":%s,"after":%s},"verified_bytes":{"before":%s,"after":%s}},"c2_stream":{"expect":"%s","checked":%s,"metric":"%s","metric_present_after":%s,"before":%s,"after":%s,"delta":%s,"expected_delta":%s}}\n' \
    "$P2_EXECUTION_ID" "$phase" "$P2_VARIANT" "$bool_requests" "$match_requests" "$valid" \
    "$( [ -n "$reason" ] && printf '\"%s\"' "$reason" || printf 'null' )" \
    "$cpu_steal_percent" "$P2_CPU_STEAL_MAX_PERCENT" "$cpu_steal_within_limit" \
    "$( [ -n "$cpu_steal_reason" ] && printf '\"%s\"' "$cpu_steal_reason" || printf 'null' )" \
    "$blocks_metrics_emitted" "$ratio" "$blocks_ratio_target_pass" "$blocks_ratio_verdict" \
    "${direct_before:-null}" "${direct_after:-null}" "${direct_delta:-null}" \
    "${generic_before:-null}" "${generic_after:-null}" "${generic_delta:-null}" \
    "${read_before:-null}" "${read_after:-null}" "${read_delta:-null}" \
    "${total_before:-null}" "${total_after:-null}" "${total_delta:-null}" \
    "${segments_before:-null}" "${segments_after:-null}" "${segment_delta:-null}" \
    "$integrity_required" \
    "${integrity_bytes_before:-null}" "${integrity_bytes_after:-null}" \
    "${integrity_hash_failures_before:-null}" "${integrity_hash_failures_after:-null}" \
    "${integrity_fallbacks_before:-null}" "${integrity_fallbacks_after:-null}" \
    "${integrity_fallback_fields_before:-null}" "${integrity_fallback_fields_after:-null}" \
    "${integrity_verified_bytes_before:-null}" "${integrity_verified_bytes_after:-null}" \
    "$SURCH_C2_STREAM_EXPECT" "$c2_checked" "$SURCH_C2_STREAM_METRIC" "$c2_present_after" \
    "$c2_before" "$c2_after" "$c2_delta" "$c2_expected" \
    >> "$P2_PHASE_STATUS"
  [ "$valid" = true ]
}

p2_extract_warm_bodies(){
  local source="$1"
  local destination="$2"
  local first="$3"
  local count="$4"
  local actual
  awk -v first="$first" -v count="$count" 'NR >= first && NR < first + count { print }' "$source" > "$destination" || return 1
  actual=$(wc -l < "$destination" 2>/dev/null); actual=${actual:-0}
  [ "$actual" -eq "$count" ]
}

p2_capture_phase(){
  local base="$1"
  local phase="$2"
  local bodies="$3"
  local client_raw="$4"
  local took_raw="$5"
  local overhead_raw="$6"
  local wanted="$7"
  local bool_requests="$8"
  local match_requests="$9"
  local before="$OUT_DIR/$ENGINE.p2.prom.${phase}.before.prom"
  local after="$OUT_DIR/$ENGINE.p2.prom.${phase}.after.prom"
  local responses_raw="$OUT_DIR/$ENGINE.p2.responses.${phase}.raw.ndjson"
  local responses_canonical="$OUT_DIR/$ENGINE.p2.responses.${phase}.canonical.ndjson"
  local cpu_before=""
  local cpu_after=""
  local cpu_steal_percent="null"
  local cpu_steal_within_limit=false
  local cpu_steal_reason=""
  # Le steal est borné à la fenêtre de chaque phase chaude. L'indexation peut
  # durer des dizaines de minutes et accumuler un steal sans rapport avec les
  # latences A/B observées ; une lecture locale protège réellement la mesure.
  cpu_before=$(p2_cpu_stat 2>/dev/null || true)
  if ! p2_snapshot_metrics "$base" "$before" "${phase}_before"; then
    PROBE_CAPTURE_REASON="${P2_METRICS_REASON:-${phase}_prometheus_before_failed}"
    return 1
  fi
  if ! p2_capture_telemetry "$CID" "$phase" before "$before"; then
    PROBE_CAPTURE_REASON="${P2_METRICS_REASON:-${phase}_telemetry_before_failed}"
    return 1
  fi
  if ! capture_probe_samples "$base" "$bodies" "$client_raw" "$took_raw" "$overhead_raw" "$wanted" "$phase" "$responses_raw"; then
    return 1
  fi
  if ! jq -cS '{hits_total: .hits.total, max_score: .hits.max_score, hits: [.hits.hits[] | {_id: ._id, _score: ._score, _source: ._source}]}' \
      "$responses_raw" > "$responses_canonical" \
     || [ "$(wc -l < "$responses_canonical" 2>/dev/null || echo 0)" -ne "$wanted" ]; then
    PROBE_CAPTURE_REASON="${phase}_response_canonicalization_failed"
    return 1
  fi
  if ! p2_snapshot_metrics "$base" "$after" "${phase}_after"; then
    PROBE_CAPTURE_REASON="${P2_METRICS_REASON:-${phase}_prometheus_after_failed}"
    return 1
  fi
  if ! p2_capture_telemetry "$CID" "$phase" after "$after" "$OUT_DIR/$ENGINE.p2.cgroup.${phase}.before.io.stat"; then
    PROBE_CAPTURE_REASON="${P2_METRICS_REASON:-${phase}_telemetry_after_failed}"
    return 1
  fi
  cpu_after=$(p2_cpu_stat 2>/dev/null || true)
  if [ -n "$cpu_before" ] && [ -n "$cpu_after" ] \
     && p2_cpu_steal_percent "$cpu_before" "$cpu_after" >/dev/null 2>&1; then
    cpu_steal_percent=$(p2_cpu_steal_percent "$cpu_before" "$cpu_after")
    if p2_number_le "$cpu_steal_percent" "$P2_CPU_STEAL_MAX_PERCENT"; then
      cpu_steal_within_limit=true
    else
      cpu_steal_reason="cpu_steal_${cpu_steal_percent}_above_${P2_CPU_STEAL_MAX_PERCENT}"
    fi
  else
    cpu_steal_reason="cpu_steal_unreadable"
  fi
  if ! p2_write_phase_status "$phase" "$bool_requests" "$match_requests" "$before" "$after" \
      "$cpu_steal_percent" "$cpu_steal_within_limit" "$cpu_steal_reason"; then
    PROBE_CAPTURE_REASON="${phase}_routing_invalid_${P2_PHASE_REASON:-unknown}"
    return 1
  fi
}

p2_quantiles_with_max(){
  local raw="$1"
  local scale="$2"
  sort -n "$raw" | awk -v scale="$scale" '
    function nearest_rank(n, q, raw, rank) {
      raw = n * q; rank = int(raw); if (rank < raw) rank++
      return (rank < 1) ? 1 : rank
    }
    { a[NR] = $1 }
    END {
      if (NR == 0) exit 1
      # La nouvelle ligne est contractuelle : p2_write_stat vérifie le statut
      # de `read`. Sans délimiteur final, Bash renseigne les quatre quantiles
      # mais retourne 1 à EOF, ce qui invalide à tort une série pourtant
      # complète et numérique. Elle ne relâche donc aucune gate de mesure.
      printf "%.2f %.2f %.2f %.2f\n", a[nearest_rank(NR, 0.50)] * scale, a[nearest_rank(NR, 0.95)] * scale, a[nearest_rank(NR, 0.99)] * scale, a[NR] * scale
    }
  '
}

p2_write_stat(){
  local phase="$1"
  local kind="$2"
  local metric="$3"
  local raw="$4"
  local scale="$5"
  local wanted="$6"
  local p50
  local p95
  local p99
  local max
  local actual
  actual=$(wc -l < "$raw" 2>/dev/null); actual=${actual:-0}
  [ "$actual" -eq "$wanted" ] || return 1
  if [ "$metric" = "probe" ]; then
    probe_overhead_file_is_valid "$raw" "$wanted" "p2_${phase}_${kind}" || return 1
  else
    probe_series_file_is_valid "$raw" "$wanted" "p2_${phase}_${kind}" "$metric" || return 1
  fi
  read -r p50 p95 p99 max < <(p2_quantiles_with_max "$raw" "$scale") || return 1
  printf '{"phase":"%s","kind":"%s","metric":"%s","raw_file":"%s","n":%s,"unit":"ms","p50":%s,"p95":%s,"p99":%s,"max":%s}\n' \
    "$phase" "$kind" "$metric" "$raw" "$wanted" "$p50" "$p95" "$p99" "$max" >> "$P2_STATS_JSONL"
}

p2_split_and_stat_phase(){
  local phase="$1"
  local client="$2"
  local took="$3"
  local overhead="$4"
  local bool_count="$5"
  local match_count="$6"
  local kind
  local src
  local out
  local metric
  local scale
  local wanted
  for kind in bool match; do
    case "$kind" in
      bool) wanted="$bool_count" ;;
      match) wanted="$match_count" ;;
    esac
    [ "$wanted" -gt 0 ] || continue
    for spec in "client:$client:1000" "took:$took:1" "probe:$overhead:1"; do
      metric=${spec%%:*}; spec=${spec#*:}; src=${spec%:*}; scale=${spec##*:}
      out="$OUT_DIR/$ENGINE.p2.${phase}.${kind}.${metric}$( [ "$metric" = client ] && printf '_s' || printf '_ms' )"
      if [ "$bool_count" -eq 0 ] || [ "$match_count" -eq 0 ]; then
        cp "$src" "$out"
      elif [ "$kind" = "bool" ]; then
        awk 'NR % 2 == 1 { print }' "$src" > "$out"
      else
        awk 'NR % 2 == 0 { print }' "$src" > "$out"
      fi
      p2_write_stat "$phase" "$kind" "$metric" "$out" "$scale" "$wanted" || return 1
    done
  done
}

# ---- C2 hors protocole P2 : scrape du compteur autour de chaque phase ----
# Le chemin ES/L2 est précisément celui qui a produit le ratio agrégé
# historique : il doit porter la même preuve d'activation que le protocole
# fermé. Le scrape a lieu HORS de la fenêtre chronométrée (les latences sont
# des `time_total` par requête), il ne peut donc pas polluer les séries.
c2_snapshot_metrics(){
  local base="$1"
  local out="$2"
  local phase="$3"
  C2_SNAPSHOT_REASON=""
  : > "$out"
  if ! docker run --rm $AUXCAP --network "$NET" curlimages/curl:8.10.1 \
    --fail-with-body --silent --show-error "$base/_prometheus_metrics" > "$out"; then
    C2_SNAPSHOT_REASON="${phase}_c2_prometheus_curl_failed"
    return 1
  fi
  [ -s "$out" ] || { C2_SNAPSHOT_REASON="${phase}_c2_prometheus_empty"; return 1; }
}

c2_phase_begin(){
  local base="$1"
  local phase="$2"
  [ "$C2_STREAM_ENABLED" = true ] || return 0
  C2_PHASE_BEFORE="$OUT_DIR/$ENGINE.c2.$phase.before.prom"
  if ! c2_snapshot_metrics "$base" "$C2_PHASE_BEFORE" "$phase"; then
    C2_STREAM_RUN_VALID=false
    C2_STREAM_RUN_REASON="${C2_SNAPSHOT_REASON:-${phase}_c2_before_failed}"
    return 1
  fi
}

# `exact=true` : la phase ne contient que des `match` prouvés mono-token
# (sonde fixe) — attente stricte. `exact=false` : les corps viennent du corpus
# brut, l'attente est l'encadrement [mono_lower_bound ; match_requests].
c2_phase_end(){
  local base="$1"
  local phase="$2"
  local match_requests="$3"
  local mono_lower_bound="$4"
  local exact="$5"
  local after
  local phase_valid=true
  [ "$C2_STREAM_ENABLED" = true ] || return 0
  after="$OUT_DIR/$ENGINE.c2.$phase.after.prom"
  if ! c2_snapshot_metrics "$base" "$after" "$phase"; then
    C2_STREAM_RUN_VALID=false
    C2_STREAM_RUN_REASON="${C2_SNAPSHOT_REASON:-${phase}_c2_after_failed}"
    return 1
  fi
  if [ "$exact" = true ]; then
    c2_stream_phase_verdict "$C2_PHASE_BEFORE" "$after" "$match_requests" || phase_valid=false
  else
    c2_stream_phase_verdict_bounded "$C2_PHASE_BEFORE" "$after" "$match_requests" "$mono_lower_bound" || phase_valid=false
  fi
  printf '{"engine":"%s","phase":"%s","expect":"%s","exact_expectation":%s,"metric":"%s","metric_present_after":%s,"match_requests":%s,"mono_token_lower_bound":%s,"before":%s,"after":%s,"delta":%s,"expected_delta":"%s","valid":%s,"reason":%s}\n' \
    "$ENGINE" "$phase" "$SURCH_C2_STREAM_EXPECT" "$exact" "$SURCH_C2_STREAM_METRIC" \
    "${C2_STREAM_PRESENT_AFTER:-false}" "$match_requests" "$mono_lower_bound" \
    "${C2_STREAM_BEFORE:-null}" "${C2_STREAM_AFTER:-null}" "${C2_STREAM_DELTA:-null}" \
    "${C2_STREAM_EXPECTED:-}" "$phase_valid" \
    "$( [ -n "$C2_STREAM_REASON" ] && printf '"%s"' "$C2_STREAM_REASON" || printf 'null' )" \
    >> "$C2_STREAM_JSONL"
  if [ "$phase_valid" != true ]; then
    C2_STREAM_RUN_VALID=false
    C2_STREAM_RUN_REASON="${C2_STREAM_REASON:-${phase}_c2_stream_invalid}"
    return 1
  fi
}

# ---- C1 hors protocole P2 : scrape des compteurs d'élagage autour des phases --
# `c2_snapshot_metrics` récupère l'export Prometheus COMPLET malgré son nom
# historique : quand la preuve C2 est active, ses instantanés portent déjà les
# compteurs C1 et sont réutilisés tels quels — aucune requête supplémentaire.
c1_phase_begin(){
  local base="$1"
  local phase="$2"
  [ "$C1_ACTIVATION_ENABLED" = true ] || return 0
  if [ "$C2_STREAM_ENABLED" = true ] && [ -s "$OUT_DIR/$ENGINE.c2.$phase.before.prom" ]; then
    C1_PHASE_BEFORE="$OUT_DIR/$ENGINE.c2.$phase.before.prom"
    return 0
  fi
  C1_PHASE_BEFORE="$OUT_DIR/$ENGINE.c1.$phase.before.prom"
  if ! c2_snapshot_metrics "$base" "$C1_PHASE_BEFORE" "$phase"; then
    C1_ACTIVATION_RUN_VALID=false
    C1_ACTIVATION_RUN_REASON="${C2_SNAPSHOT_REASON:-${phase}_c1_before_scrape_failed}"
    return 1
  fi
}

c1_phase_end(){
  local base="$1"
  local phase="$2"
  local after
  [ "$C1_ACTIVATION_ENABLED" = true ] || return 0
  if [ -z "$C1_PHASE_BEFORE" ] || [ ! -s "$C1_PHASE_BEFORE" ]; then
    C1_ACTIVATION_RUN_VALID=false
    C1_ACTIVATION_RUN_REASON="${phase}_c1_before_snapshot_missing"
    return 1
  fi
  if [ "$C2_STREAM_ENABLED" = true ] && [ -s "$OUT_DIR/$ENGINE.c2.$phase.after.prom" ]; then
    after="$OUT_DIR/$ENGINE.c2.$phase.after.prom"
  else
    after="$OUT_DIR/$ENGINE.c1.$phase.after.prom"
    if ! c2_snapshot_metrics "$base" "$after" "$phase"; then
      C1_ACTIVATION_RUN_VALID=false
      C1_ACTIVATION_RUN_REASON="${C2_SNAPSHOT_REASON:-${phase}_c1_after_scrape_failed}"
      return 1
    fi
  fi
  c1_phase_record "$phase" "$C1_PHASE_BEFORE" "$after"
}

# Snapshot Prometheus brut par phase. Les compteurs restent bornés côté
# serveur; les distributions exactes sont dans le JSONL, jamais dans des
# summaries Prometheus.
snapshot_source_fetch_metrics(){
  local base="$1"
  local out="$2"
  local phase="$3"
  local require_metrics="$4"
  SOURCE_FETCH_SCRAPE_REASON=""
  : > "$out"
  if ! docker run --rm $AUXCAP --network "$NET" curlimages/curl:8.10.1 \
    --fail-with-body --silent --show-error "$base/_prometheus_metrics" \
    | awk '/^# (HELP|TYPE) surch_source_fetch_|^surch_source_fetch_/' > "$out"; then
    SOURCE_FETCH_SCRAPE_REASON="${phase}_prometheus_curl_exit_nonzero"
    return 1
  fi
  if [ "$require_metrics" = "1" ] \
     && { [ ! -s "$out" ] \
       || ! grep -q '^surch_source_fetch_requests_total' "$out" \
       || ! grep -q '^surch_source_fetch_requested_ids_total' "$out" \
       || ! grep -q '^surch_source_fetch_workers_total' "$out" \
       || ! grep -q '^surch_source_fetch_profile_records_total' "$out"; }; then
    SOURCE_FETCH_SCRAPE_REASON="${phase}_prometheus_expected_metrics_missing"
    return 1
  fi
}

# Soustrait seulement les compteurs monotones. Les summaries et les gauges ne
# passent jamais cette barrière : aucun quantile Prometheus n'est donc delta.
source_fetch_phase_delta(){
  local before="$1"
  local after="$2"
  local out="$3"
  awk '
    function key(line, value_start, result) {
      result = line
      sub(/[[:space:]][^[:space:]]+$/, "", result)
      return result
    }
    NR == FNR {
      if ($0 ~ /^surch_source_fetch_.*_total(\{|[[:space:]])/) previous[key($0)] = $NF + 0
      next
    }
    $0 ~ /^surch_source_fetch_.*_total(\{|[[:space:]])/ {
      sample = key($0)
      printf "%s %.17g\n", sample, (($NF + 0) - ((sample in previous) ? previous[sample] : 0))
    }
  ' "$before" "$after" > "$out"
}

# Somme un compteur dans un delta Prometheus. Les familles sont connues et
# sans labels libres; un nom absent vaut zero pour rendre les gates explicites.
source_fetch_counter_total(){
  local delta="$1"
  local metric="$2"
  awk -v metric="$metric" '
    substr($1, 1, length(metric)) == metric && (substr($1, length(metric) + 1, 1) == "" || substr($1, length(metric) + 1, 1) == "{") {
      total += $NF
    }
    END { printf "%.0f", total + 0 }
  ' "$delta"
}

# Exporte le prefixe nouveau d'un JSONL append-only apres une phase stable.
# Le runner ne lit le fichier qu'apres le retour de tous les curls : il n'y a
# donc pas de lecture concurrente d'une ligne en cours d'ecriture. Le JSONL
# annote la phase ici, sous controle du harnais, pour les filtres/bootstrap.
source_fetch_export_phase(){
  local cid="$1"
  local container_file="$2"
  local snapshot="$3"
  local out="$4"
  local phase="$5"
  local previous="$6"
  SOURCE_FETCH_ARTIFACT_REASON=""
  if ! docker cp "$cid:$container_file" "$snapshot" >/dev/null 2>&1; then
    SOURCE_FETCH_ARTIFACT_REASON="${phase}_profile_jsonl_copy_failed"
    return 1
  fi
  local total
  local start
  total=$(wc -l < "$snapshot" 2>/dev/null); total=${total:-0}
  case "$total:$previous" in *[!0-9:]* )
    SOURCE_FETCH_ARTIFACT_REASON="${phase}_profile_jsonl_count_invalid"; return 1;;
  esac
  if [ "$total" -lt "$previous" ]; then
    SOURCE_FETCH_ARTIFACT_REASON="${phase}_profile_jsonl_non_monotonic"; return 1
  fi
  start=$((previous + 1))
  if ! tail -n +"$start" "$snapshot" | awk -v phase="$phase" '
    function has_number(name) {
      return match($0, "\\\"" name "\\\":[0-9]+")
    }
    {
      if ($0 !~ /^\{"mode":"(parallel|sequential)",/)
        invalid = 1
      split("requested_ids hydrated_hits bytes fetch_wall_us pread_sum_us pread_max_us decode_sum_us decode_max_us json_sum_us json_max_us workers_effectifs", names, " ")
      for (i in names) if (!has_number(names[i])) invalid = 1
      if (invalid) exit 1
      sub(/}$/, ",\"phase\":\"" phase "\"}")
      print
    }
  ' > "$out"; then
    SOURCE_FETCH_ARTIFACT_REASON="${phase}_profile_jsonl_invalid"
    return 1
  fi
  SOURCE_FETCH_ARTIFACT_RECORDS=$((total - previous))
}

# Le nombre de lignes exportees doit être celui que le compteur monotone dit
# avoir ecrit. Toute erreur d'I/O ou troncature de la borne 4096 invalide L2.
source_fetch_artifact_matches_delta(){
  local delta="$1"
  local artifact="$2"
  local expected
  local actual
  local dropped
  local failures
  expected=$(source_fetch_counter_total "$delta" surch_source_fetch_profile_records_total)
  dropped=$(source_fetch_counter_total "$delta" surch_source_fetch_profile_dropped_total)
  failures=$(source_fetch_counter_total "$delta" surch_source_fetch_profile_write_failures_total)
  actual=$(wc -l < "$artifact" 2>/dev/null); actual=${actual:-0}
  [ "$expected" -eq "$actual" ] && [ "$dropped" -eq 0 ] && [ "$failures" -eq 0 ]
}

source_fetch_random_hydrated_eight_plus(){
  awk '
    /"phase":"random"/ {
      value = $0
      sub(/^.*"hydrated_hits":/, "", value)
      sub(/,.*/, "", value)
      if (value ~ /^[0-9]+$/ && value + 0 >= 8) count++
    }
    END { printf "%.0f", count + 0 }
  ' "$1"
}

source_fetch_no_source_delta_is_zero(){
  awk '
    /^surch_source_fetch_(requests|hits|bytes|decoded_bytes)_total(\{|[[:space:]])/ {
      seen = 1
      if (($NF + 0) != 0) invalid = 1
    }
    END { exit !(seen && !invalid) }
  ' "$1"
}

# Sonde froide L2 : chaque requête est précédée d'un reclaim cgroup v2.
#
# CE QUI A CHANGÉ, ET POURQUOI. La version précédente écrivait dans
# `memory.reclaim` la cible `min(file_before, memory.current)`, c'est-à-dire la
# TOTALITÉ du cache de pages en une seule écriture, cinquante fois de suite, et
# traitait tout EAGAIN comme un échec dur. Sur un hôte sans swap — le cas
# NOMINAL d'un banc de bases de données — l'anonyme est irrécupérable : ES échoue
# au 11e reclaim sur 50, surch au 28e dans le run témoin. Le 50/50 obtenu une
# fois n'était pas une propriété, c'était de la chance. Le gate exigeait donc
# quelque chose de physiquement inatteignable, et détruisait au passage le
# livrable central (ratios par forme non calculables sur des effectifs
# divergents).
#
# Le protocole retenu, à seuil PRÉ-ENGAGÉ et identique aux deux moteurs :
#   1. la cible demandée ne porte QUE sur le cache de pages `file`, jamais sur
#      `memory.current` qui agrège de l'anonyme non réclamable, et n'en demande
#      que COLD_RECLAIM_REQUEST_PERCENT % : le noyau garde une marge au lieu
#      d'être placé sur sa borne exacte ;
#   2. la fraction RÉELLEMENT évincée est mesurée avant/après à CHAQUE tentative
#      et journalisée — c'est elle, et non le code de retour de l'écriture, qui
#      dit si la lecture qui suit est froide ;
#   3. la tentative n'échoue QUE sous COLD_RECLAIM_MIN_EVICTED_PERCENT, et
#      l'écart exact au seuil est alors journalisé dans la raison.
#
# Colonnes de l'audit TSV — une ligne par TENTATIVE, y compris celle qui échoue :
#   1 request_no  2 file_before  3 file_after  4 file_after_max  5 memory_current
#   6 reclaim_target  7 write_rc  8 evicted_bytes  9 evicted_percent
#   10 min_evicted_percent  11 verdict
capture_cold_samples(){
  local base="$1"
  local bodies="$2"
  local client_raw="$3"
  local took_raw="$4"
  local overhead_raw="$5"
  local audit="$6"
  local reclaim_path="$7"
  local stat_path="$8"
  local current_path="$9"
  local writer="${10}"
  local wanted="${11}"
  local responses_raw="${12:-}"
  local body
  local file_before
  local file_after
  local file_after_max
  local memory_current
  local reclaim_target
  local completed=0
  local request_no
  local one_body
  local one_client
  local one_took
  local one_overhead
  local one_responses
  local write_rc
  COLD_CAPTURE_REASON=""
  COLD_CAPTURE_COMPLETED=0
  : > "$client_raw"; : > "$took_raw"; : > "$overhead_raw"
  : > "$audit"
  one_body="$client_raw.one_body.ndjson"
  one_client="$client_raw.one_client_s"
  one_took="$client_raw.one_took_ms"
  one_overhead="$client_raw.one_probe_overhead_ms"
  one_responses="$client_raw.one_responses.ndjson"
  [ -z "$responses_raw" ] || : > "$responses_raw"

  while IFS= read -r body; do
    [ "$completed" -ge "$wanted" ] && break
    request_no=$((completed + 1))
    file_before=$(awk '/^file /{print $2; exit}' "$stat_path" 2>/dev/null)
    memory_current=$(cat "$current_path" 2>/dev/null)
    case "$file_before" in ''|*[!0-9]*)
      COLD_CAPTURE_REASON="memory_stat_or_current_invalid_before_request_$request_no"
      COLD_CAPTURE_COMPLETED="$completed"
      return 1;;
    esac
    case "$memory_current" in ''|*[!0-9]*)
      COLD_CAPTURE_REASON="memory_stat_or_current_invalid_before_request_$request_no"
      COLD_CAPTURE_COMPLETED="$completed"
      return 1;;
    esac
    file_after_max=$(( file_before / 5 ))
    if [ "$file_after_max" -lt "$COLD_FILE_CACHE_FLOOR_BYTES" ]; then
      file_after_max="$COLD_FILE_CACHE_FLOOR_BYTES"
    fi
    # La cible ne dérive QUE du cache de pages : `memory.current` agrège
    # l'anonyme, irrécupérable sans swap, et le demander garantissait l'EAGAIN.
    reclaim_target=$(( file_before * COLD_RECLAIM_REQUEST_PERCENT / 100 ))

    write_rc=0
    if [ "$reclaim_target" -ge 1 ]; then
      if [ "$writer" = "sudo" ]; then
        sudo -n sh -c 'printf "%s\\n" "$1" > "$2"' sh "$reclaim_target" "$reclaim_path" >/dev/null 2>&1 \
          || write_rc=$?
      else
        { printf '%s\n' "$reclaim_target" > "$reclaim_path"; } 2>/dev/null || write_rc=$?
      fi
    fi
    file_after=$(awk '/^file /{print $2; exit}' "$stat_path" 2>/dev/null)
    case "$file_after" in ''|*[!0-9]*)
      COLD_CAPTURE_REASON="memory_stat_file_absent_after_request_$request_no"
      COLD_CAPTURE_COMPLETED="$completed"
      return 1;;
    esac
    # Le verdict porte sur la fraction MESURÉE, pas sur `write_rc` : un EAGAIN
    # qui a tout de même évincé la quasi-totalité du cache décrit une lecture
    # froide. `write_rc` reste journalisé pour l'analyse.
    cold_reclaim_evaluate "$file_before" "$file_after"
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
      "$request_no" "$file_before" "$file_after" "$file_after_max" "$memory_current" \
      "$reclaim_target" "$write_rc" "$COLD_RECLAIM_EVICTED_BYTES" "$COLD_RECLAIM_EVICTED_PERCENT" \
      "$COLD_RECLAIM_MIN_EVICTED_PERCENT" "$COLD_RECLAIM_VERDICT" >> "$audit"
    case "$COLD_RECLAIM_VERDICT" in
      ok|ok_residual_under_floor) ;;
      *)
        COLD_CAPTURE_REASON="cold_reclaim_evicted_${COLD_RECLAIM_EVICTED_PERCENT}_percent_below_${COLD_RECLAIM_MIN_EVICTED_PERCENT}_gap_${COLD_RECLAIM_GAP_PERCENT}_before_request_${request_no}_residual_${file_after}_of_${file_before}_target_${reclaim_target}_write_rc_${write_rc}"
        err "sonde froide : tentative $request_no rejetée — évincé ${COLD_RECLAIM_EVICTED_PERCENT}% du cache de pages (${COLD_RECLAIM_EVICTED_BYTES} o sur ${file_before} o), seuil pré-engagé ${COLD_RECLAIM_MIN_EVICTED_PERCENT}%, écart ${COLD_RECLAIM_GAP_PERCENT} points, cible demandée ${reclaim_target} o, write_rc=${write_rc}, verdict=${COLD_RECLAIM_VERDICT}"
        COLD_CAPTURE_COMPLETED="$completed"
        return 1;;
    esac

    printf '%s\n' "$body" > "$one_body"
    # Le reclaim doit précéder chaque transfert cold : cette phase garde donc
    # une invocation curl isolée par requête, explicitement déclarée dans la
    # scorecard, plutôt que de simuler une réutilisation incompatible avec le
    # protocole d'éviction vérifié.
    if [ -n "$responses_raw" ]; then
      capture_probe_samples "$base" "$one_body" "$one_client" "$one_took" "$one_overhead" 1 cold "$one_responses"
    else
      capture_probe_samples "$base" "$one_body" "$one_client" "$one_took" "$one_overhead" 1 cold
    fi
    if [ "$?" -ne 0 ]; then
      COLD_CAPTURE_REASON="${PROBE_CAPTURE_REASON}_after_reclaim_$request_no"
      COLD_CAPTURE_COMPLETED="$completed"
      return 1
    fi
    cat "$one_client" >> "$client_raw"
    cat "$one_took" >> "$took_raw"
    cat "$one_overhead" >> "$overhead_raw"
    [ -z "$responses_raw" ] || cat "$one_responses" >> "$responses_raw"
    completed=$((completed + 1))
  done < "$bodies"

  COLD_CAPTURE_COMPLETED="$completed"
  if [ "$completed" -ne "$wanted" ]; then
    COLD_CAPTURE_REASON="probe_bodies_short_${completed}_of_${wanted}"
    return 1
  fi
  [ "$(wc -l < "$audit" 2>/dev/null || echo 0)" -eq "$wanted" ] || {
    COLD_CAPTURE_REASON="cold_reclaim_audit_count_invalid"
    return 1
  }
  if ! probe_series_file_is_valid "$client_raw" "$wanted" cold client_s \
     || ! probe_series_file_is_valid "$took_raw" "$wanted" cold took_ms; then
    COLD_CAPTURE_REASON="$PROBE_CAPTURE_REASON"
    return 1
  fi
  if ! probe_overhead_file_is_valid "$overhead_raw" "$wanted" cold; then
    COLD_CAPTURE_REASON="$PROBE_CAPTURE_REASON"
    return 1
  fi
  if [ -n "$responses_raw" ] && [ "$(wc -l < "$responses_raw" 2>/dev/null || echo 0)" -ne "$wanted" ]; then
    COLD_CAPTURE_REASON="cold_responses_raw_line_count_invalid"
    return 1
  fi
}

# Un échec de sonde reste visible dans la scorecard sans inventer des
# quantiles à zéro. Le code appelant reçoit aussi un statut non nul pour
# arrêter le run avec un échec fermé après avoir conservé ce diagnostic.
record_invalid_measurement(){
  local engine="$1"
  local count="$2"
  local indexed="$3"
  local item_errors="$4"
  local reason="$5"
  printf '{"engine":"%s","mem_limit":"%s","cpuset":"%s","probe_cpuset":"%s","survived_boot":true,"survived_index":true,"count":%s,"expected":%s,"indexed":%s,"item_errors":%s,"measurement_valid":false,"measurement_invalid_reason":"%s","lat_p50_ms":null,"lat_p95_ms":null,"lat_p99_ms":null,"lat_rand_p50_ms":null,"lat_rand_p95_ms":null,"lat_rand_p99_ms":null,"lat_no_source_p50_ms":null,"lat_no_source_p95_ms":null,"lat_no_source_p99_ms":null,"lat_cold_p50_ms":null,"lat_cold_p95_ms":null,"lat_cold_p99_ms":null,"lat_fixed_client_s_file":null,"lat_fixed_took_ms_file":null,"lat_fixed_probe_overhead_ms_file":null,"lat_fixed_client_p50_ms":null,"lat_fixed_client_p95_ms":null,"lat_fixed_client_p99_ms":null,"lat_fixed_took_p50_ms":null,"lat_fixed_took_p95_ms":null,"lat_fixed_took_p99_ms":null,"lat_fixed_probe_overhead_p50_ms":null,"lat_fixed_probe_overhead_p95_ms":null,"lat_fixed_probe_overhead_p99_ms":null,"lat_rand_client_s_file":null,"lat_rand_took_ms_file":null,"lat_rand_probe_overhead_ms_file":null,"lat_rand_client_p50_ms":null,"lat_rand_client_p95_ms":null,"lat_rand_client_p99_ms":null,"lat_rand_took_p50_ms":null,"lat_rand_took_p95_ms":null,"lat_rand_took_p99_ms":null,"lat_rand_probe_overhead_p50_ms":null,"lat_rand_probe_overhead_p95_ms":null,"lat_rand_probe_overhead_p99_ms":null,"lat_no_source_client_s_file":null,"lat_no_source_took_ms_file":null,"lat_no_source_probe_overhead_ms_file":null,"lat_no_source_client_p50_ms":null,"lat_no_source_client_p95_ms":null,"lat_no_source_client_p99_ms":null,"lat_no_source_took_p50_ms":null,"lat_no_source_took_p95_ms":null,"lat_no_source_took_p99_ms":null,"lat_no_source_probe_overhead_p50_ms":null,"lat_no_source_probe_overhead_p95_ms":null,"lat_no_source_probe_overhead_p99_ms":null,"lat_cold_client_s_file":null,"lat_cold_took_ms_file":null,"lat_cold_probe_overhead_ms_file":null,"lat_cold_client_p50_ms":null,"lat_cold_client_p95_ms":null,"lat_cold_client_p99_ms":null,"lat_cold_took_p50_ms":null,"lat_cold_took_p95_ms":null,"lat_cold_took_p99_ms":null,"lat_cold_probe_overhead_p50_ms":null,"lat_cold_probe_overhead_p95_ms":null,"lat_cold_probe_overhead_p99_ms":null}\n' \
    "$engine" "$MEM_LIMIT" "$CPUSET" "$PROBE_CPUSET" "$count" "$NDOCS" "$indexed" "$item_errors" "$reason" > "$OUT_DIR/$engine.json"
}

run_engine(){
  local ENGINE="$1"
  local CID
  local PORT
  local HEAP
  local HALF
  prepare_feeder_tmp "$ENGINE" || return 1
  # Artefacts par moteur des deux nouveaux garde-fous : preuve d'activation C2
  # (besoin 2) et ventilation par forme (besoin 1). Ils sont remis à zéro ici,
  # jamais réutilisés d'un moteur à l'autre.
  C2_STREAM_JSONL="$OUT_DIR/$ENGINE.c2-stream.jsonl"
  PROBE_BY_FORM_JSONL="$OUT_DIR/$ENGINE.by-form.jsonl"
  C2_STREAM_RUN_VALID=true
  C2_STREAM_RUN_REASON=""
  C2_PHASE_BEFORE=""
  PROBE_FORM_STATS_RUN_VALID=true
  PROBE_FORM_STATS_RUN_REASON=""
  : > "$C2_STREAM_JSONL"
  : > "$PROBE_BY_FORM_JSONL"
  # Sous P2_MEASURE=1, la preuve C2 est portée phase par phase par
  # `p2_write_phase_status` (attente EXACTE, corps mono-token prouvés) : pas de
  # scrape supplémentaire, donc aucune perturbation du protocole du témoin
  # autonome. Hors P2, c'est ce scrape-ci qui porte la preuve.
  if [ "$ENGINE" = "surch" ] && [ "$SURCH_C2_STREAM_EXPECT" != "off" ] && [ "$P2_MEASURE" != "1" ]; then
    C2_STREAM_ENABLED=true
  else
    C2_STREAM_ENABLED=false
  fi
  # C1 : compteurs d'élagage / terminaison anticipée. Même règle que C2 — jamais
  # sous protocole P2, jamais pour ES (compteurs propres à surch).
  C1_ACTIVATION_JSONL="$OUT_DIR/$ENGINE.c1-activation.jsonl"
  C1_ACTIVATION_RUN_VALID=true
  C1_ACTIVATION_RUN_REASON=""
  C1_PHASE_BEFORE=""
  : > "$C1_ACTIVATION_JSONL"
  if [ "$ENGINE" = "surch" ] && [ "$SURCH_C1_EXPECT" != "off" ] && [ "$P2_MEASURE" != "1" ]; then
    C1_ACTIVATION_ENABLED=true
  else
    C1_ACTIVATION_ENABLED=false
  fi
  if [ "$P2_MEASURE" = "1" ]; then
    [ "$ENGINE" = "surch" ] || { err "P2 ne mesure que Surch (ENGINE=$ENGINE refusé)"; return 1; }
    P2_PHASE_STATUS="$OUT_DIR/$ENGINE.p2.phase-status.jsonl"
    P2_STATS_JSONL="$OUT_DIR/$ENGINE.p2.stats.jsonl"
    P2_TELEMETRY_JSONL="$OUT_DIR/$ENGINE.p2.telemetry.jsonl"
    : > "$P2_PHASE_STATUS"; : > "$P2_STATS_JSONL"; : > "$P2_TELEMETRY_JSONL"
  fi
  CID="fairab-$ENGINE"
  docker rm -f "$CID" >/dev/null 2>&1 || true
  # heap ES = M/2 (Lucene mmap = l'autre moitié = page-cache, analogue au disque Surch)
  local MB
  MB=$(mem_to_mib "$MEM_LIMIT")
  local HALF=$(( MB / 2 ))
  local VOL="fairab-vol-$ENGINE"
  docker volume rm "$VOL" >/dev/null 2>&1 || true; docker volume create "$VOL" >/dev/null 2>&1
  local BASE="http://$CID:9200"

  log "=== $ENGINE : cpuset=$CPUSET mem=$MEM_LIMIT (heap ES ${HALF}m) ==="
  if [ "$ENGINE" = "es" ]; then
    docker run -d --name "$CID" --network "$NET" \
      --cpuset-cpus="$CPUSET" --memory="$MEM_LIMIT" --memory-swap="$MEM_LIMIT" \
      -v "$VOL:/usr/share/elasticsearch/data" \
      -e discovery.type=single-node -e xpack.security.enabled=false \
      -e "ES_JAVA_OPTS=-Xms${HALF}m -Xmx${HALF}m" -e bootstrap.memory_lock=false \
      "$ES_IMAGE" >/dev/null 2>&1
  else
    # surch écrit ses segments sous TMPDIR (=/tmp) : on y monte un volume pour mesurer le disque
    docker run -d --name "$CID" --network "$NET" \
      --cpuset-cpus="$CPUSET" --memory="$MEM_LIMIT" --memory-swap="$MEM_LIMIT" \
      -v "$VOL:/tmp" \
      -e SURCH_PORT=9200 -e SURCH_ELASTIC_PRODUCT_COMPAT=1 \
      ${SURCH_ENV_FILE:+--env-file "$SURCH_ENV_FILE"} \
      -e SURCH_POSTINGS_DISK="$POSTINGS_DISK" \
      ${SURCH_FLUSH_BUDGET_BYTES:+-e SURCH_FLUSH_BUDGET_BYTES="$SURCH_FLUSH_BUDGET_BYTES"} \
      ${SURCH_MERGE_FANIN:+-e SURCH_MERGE_FANIN="$SURCH_MERGE_FANIN"} \
      ${SURCH_MERGE_MAX_DOCS:+-e SURCH_MERGE_MAX_DOCS="$SURCH_MERGE_MAX_DOCS"} \
      ${SURCH_DENSIFY_BUDGET_DOCS:+-e SURCH_DENSIFY_BUDGET_DOCS="$SURCH_DENSIFY_BUDGET_DOCS"} \
      ${SURCH_SOURCE_COMPRESS:+-e SURCH_SOURCE_COMPRESS="$SURCH_SOURCE_COMPRESS"} \
      ${SURCH_SOURCE_COMPRESS_MODE:+-e SURCH_SOURCE_COMPRESS_MODE="$SURCH_SOURCE_COMPRESS_MODE"} \
      ${SURCH_SOURCE_FETCH_PARALLEL:+-e SURCH_SOURCE_FETCH_PARALLEL="$SURCH_SOURCE_FETCH_PARALLEL"} \
      -e SURCH_SOURCE_FETCH_PROFILE="$SURCH_SOURCE_FETCH_PROFILE" \
      -e SURCH_SOURCE_FETCH_PROFILE_FILE="$SURCH_SOURCE_FETCH_PROFILE_FILE" \
      "$SURCH_IMAGE" >/dev/null 2>&1
  fi

  # attendre healthy (ou détecter OOM précoce)
  local up=0
  local i
  for i in $(seq 1 60); do
    if docker run --rm $AUXCAP --network "$NET" curlimages/curl:8.10.1 \
      --fail-with-body --silent --show-error "$BASE/" >/dev/null 2>&1; then up=1; break; fi
    [ "$(docker inspect -f '{{.State.OOMKilled}}' "$CID" 2>/dev/null)" = "true" ] && break
    sleep 2
  done
  if [ "$up" != 1 ]; then
    err "$ENGINE : pas UP (OOMKilled=$(docker inspect -f '{{.State.OOMKilled}}' "$CID" 2>/dev/null))"
    echo "{\"engine\":\"$ENGINE\",\"mem_limit\":\"$MEM_LIMIT\",\"survived_boot\":false}" > "$OUT_DIR/$ENGINE.json"
    docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
  fi

  # créer l'index : mapping fourni (MAPPING_FILE) ou mapping minimal texte français en dur
  if [ -n "$MAPPING_FILE" ]; then
    if ! docker run --rm $AUXCAP --network "$NET" -v "$MAPPING_FILE:/mapping.json:ro" curlimages/curl:8.10.1 \
      --fail-with-body --silent --show-error -XPUT "$BASE/deces_bench" -H 'Content-Type: application/json' --data-binary @/mapping.json >/dev/null; then
      err "$ENGINE : création index avec mapping impossible"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
    fi
  else
    if ! docker run --rm $AUXCAP --network "$NET" curlimages/curl:8.10.1 --fail-with-body --silent --show-error -XPUT "$BASE/deces_bench" \
      -H 'Content-Type: application/json' -d '{"mappings":{"properties":{"nom":{"type":"text"},"prenoms":{"type":"text"},"lieu_naissance":{"type":"text"},"sexe":{"type":"keyword"},"date_naissance":{"type":"keyword"},"date_deces":{"type":"keyword"}}}}' >/dev/null; then
      err "$ENGINE : création index avec mapping minimal impossible"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
    fi
  fi

  # indexation chronométrée : bulk SÉRIE chunké (10k docs/req = 20k lignes NDJSON)
  # un _bulk unique de ~100 Mo étoufferait les moteurs ; on découpe.
  # ROBUSTE : par chunk on vérifie http_code==200 ET réponse non-vide ET on parse les items ;
  # RETRY (jusqu'à $BULK_RETRIES) un chunk transient (code!=200 / réponse vide / tronquée) ;
  # ÉCHEC DUR consigné si un chunk reste KO après retries (au lieu d'un count silencieusement court).
  local t0
  local t1
  local oom
  local bulk_rc
  local BOUT="$OUT_DIR/$ENGINE.bulklog"
  t0=$(date +%s.%N)
  docker run --rm $AUXCAP --network "$NET" --user "$(id -u):$(id -g)" \
    -v "$BULK:/bulk.ndjson:ro" -v "$FEEDER_TMP_ACTIVE_DIR:/tmp:rw" curlimages/curl:8.10.1 sh -c "
    BASE='$BASE'; REFRESH_EACH='$REFRESH_EACH'; MAXTRY='$BULK_RETRIES'
    cleanup(){ rm -f -- /tmp/chunk_* /tmp/resp.json; }
    trap cleanup 0
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM
    split -l 20000 -a 4 /bulk.ndjson /tmp/chunk_   # -a 4 : >676 chunks au 28M (57,8M lignes = 2892 chunks)
    indexed=0; item_err=0; hard=0; failed=''; n=0; dead=0
    for c in /tmp/chunk_*; do
      n=\$((n+1)); lines=\$(wc -l < \"\$c\"); docs=\$((lines/2)); ok=0; try=0
      while [ \$try -lt \$MAXTRY ]; do
        try=\$((try+1))
        code=\$(curl -s -o /tmp/resp.json -w '%{http_code}' --max-time 300 \
                 -XPOST \"\$BASE/deces_bench/_bulk\" \
                 -H 'Content-Type: application/x-ndjson' --data-binary @\"\$c\")
        sz=\$(wc -c < /tmp/resp.json 2>/dev/null); sz=\${sz:-0}
        if [ \"\$code\" = '200' ] && [ \"\$sz\" -gt 40 ]; then
          if grep -q '\"errors\":true' /tmp/resp.json; then
            # erreurs PAR ITEM (doc source invalide) : déterministe -> pas de retry, on compte les rejets
            ferr=\$(grep -o '\"status\":[45][0-9][0-9]' /tmp/resp.json | wc -l)
            item_err=\$((item_err+ferr)); indexed=\$((indexed+docs-ferr))
            echo \"[chunk \$n] 200 errors:true item_errors=\$ferr (docs source rejetes, cf ES)\" >&2
          else
            indexed=\$((indexed+docs))
          fi
          ok=1; break
        fi
        echo \"[chunk \$n] tentative \$try/\$MAXTRY KO code=\$code size=\$sz -> retry\" >&2
        sleep 2
      done
      if [ \$ok -ne 1 ]; then
        hard=1; failed=\"\$failed \$n(code\$code)\"
        echo \"[chunk \$n] ECHEC DUR apres \$MAXTRY tentatives code=\$code\" >&2
        echo \"  resp head: \$(head -c 300 /tmp/resp.json 2>/dev/null)\" >&2
        # moteur MORT (code 000 = connexion refusee/reset, ex. OOM-kill) 3 chunks d'affilee :
        # inutile de moudre les milliers de chunks restants (2892 au 28M) -> arret anticipe.
        case \$code in 000) dead=\$((dead+1));; *) dead=0;; esac
        if [ \$dead -ge 3 ]; then echo '[abort] moteur injoignable (3 chunks code=000 consecutifs) — arret anticipe' >&2; break; fi
      else
        dead=0
      fi
      [ \"\$REFRESH_EACH\" = '1' ] && curl -s -XPOST \"\$BASE/deces_bench/_refresh\" >/dev/null
    done
    echo \"BULKRESULT indexed=\$indexed item_errors=\$item_err hard_fail=\$hard failed_chunks=[\$failed ]\"
    [ \$hard -eq 0 ]
  " > "$BOUT" 2>&1
  bulk_rc=$?
  cleanup_feeder_tmp "$FEEDER_TMP_ACTIVE_DIR" || bulk_rc=1
  FEEDER_TMP_ACTIVE_DIR=""
  docker run --rm $AUXCAP --network "$NET" curlimages/curl:8.10.1 -s -XPOST "$BASE/deces_bench/_refresh" >/dev/null 2>&1
  t1=$(date +%s.%N)   # throughput = jusqu'au 1er refresh (loyal, hors matérialisation tardive)
  # 2e refresh + attente : surch ne matérialise pas le dernier lot sur un seul refresh final ;
  # ES insensible. Hors timing pour ne léser personne.
  sleep 2; docker run --rm $AUXCAP --network "$NET" curlimages/curl:8.10.1 -s -XPOST "$BASE/deces_bench/_refresh" >/dev/null 2>&1; sleep 1
  oom=$(docker inspect -f '{{.State.OOMKilled}}' "$CID" 2>/dev/null)
  local running
  running=$(docker inspect -f '{{.State.Running}}' "$CID" 2>/dev/null)
  local cnt
  cnt=$(docker run --rm $AUXCAP --network "$NET" curlimages/curl:8.10.1 -s "$BASE/deces_bench/_count" 2>/dev/null | grep -o '"count":[0-9]*' | cut -d: -f2)
  cnt=${cnt:-0}
  # résumé machine du bulk (indexé / erreurs item / échec dur / chunks KO)
  local summary
  local indexed
  local item_err
  local hard_fail
  local failed_chunks
  local expected_indexed
  summary=$(grep '^BULKRESULT' "$BOUT" 2>/dev/null | tail -1)
  indexed=$(printf '%s' "$summary" | sed -n 's/.*indexed=\([0-9]*\).*/\1/p'); indexed=${indexed:-0}
  item_err=$(printf '%s' "$summary" | sed -n 's/.*item_errors=\([0-9]*\).*/\1/p'); item_err=${item_err:-0}
  hard_fail=$(printf '%s' "$summary" | sed -n 's/.*hard_fail=\([0-9]*\).*/\1/p'); hard_fail=${hard_fail:-1}
  failed_chunks=$(printf '%s' "$summary" | sed -n 's/.*failed_chunks=\(\[[^]]*\]\).*/\1/p'); failed_chunks=${failed_chunks:-'[?]'}
  expected_indexed=$(( NDOCS - item_err ))   # ce qu'on DOIT retrouver (docs source invalides exclus, perdus des 2 côtés)

  # ---- décision, dans l'ordre : (1) mémoire, (2) échec bulk dur / perte silencieuse ----
  # (1) OOM ou conteneur mort = échec MÉMOIRE.
  if [ "$oom" = "true" ] || [ "$running" != "true" ]; then
    err "$ENGINE : OOM/mort sous $MEM_LIMIT (count=$cnt/$NDOCS OOM=$oom running=$running)"
    echo "{\"engine\":\"$ENGINE\",\"mem_limit\":\"$MEM_LIMIT\",\"survived_boot\":true,\"survived_index\":false,\"oom\":\"$oom\",\"count\":$cnt,\"expected\":$NDOCS,\"indexed\":$indexed,\"item_errors\":$item_err}" > "$OUT_DIR/$ENGINE.json"
    docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
  fi
  # (2) échec bulk : chunk KO après retries (hard_fail), OU count < ce qu'on a réellement indexé
  #     (perte silencieuse). On ÉCHOUE BRUYAMMENT avec le détail — jamais un faux succès.
  if [ "$bulk_rc" -ne 0 ] || [ "$hard_fail" != "0" ] || [ "$cnt" -lt "$expected_indexed" ]; then
    err "$ENGINE : ÉCHEC INDEXATION — count=$cnt attendu=$NDOCS (indexé=$indexed, rejets item=$item_err, attendu_indexé=$expected_indexed)"
    err "  chunks KO=$failed_chunks — extrait bulklog :"
    grep -E '^\[chunk|ECHEC|resp head|BULKRESULT' "$BOUT" 2>/dev/null | tail -12 | while IFS= read -r l; do err "    $l"; done
    echo "{\"engine\":\"$ENGINE\",\"mem_limit\":\"$MEM_LIMIT\",\"survived_boot\":true,\"survived_index\":false,\"bulk_failed\":true,\"count\":$cnt,\"expected\":$NDOCS,\"indexed\":$indexed,\"item_errors\":$item_err,\"failed_chunks\":\"$failed_chunks\"}" > "$OUT_DIR/$ENGINE.json"
    docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
  fi
  # succès : count >= attendu_indexé. Si des docs source ont été rejetés (item_err>0), c'est LÉGITIME
  # (JSON source invalide, perdu aussi par ES) et explicitement signalé — pas un count silencieusement court.
  [ "$item_err" -gt 0 ] && log "$ENGINE : $item_err doc(s) source rejeté(s) (JSON invalide) — count $cnt = $NDOCS-$item_err attendu, OK"
  if [ "$P2_MEASURE" = "1" ] && { [ "$cnt" -ne "$P2_EXPECTED_DOCS" ] || [ "$item_err" -ne 0 ] || [ "$indexed" -ne "$P2_EXPECTED_DOCS" ]; }; then
    err "P2 : count exact requis ($P2_EXPECTED_DOCS) ; reçu count=$cnt indexed=$indexed item_errors=$item_err"
    record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "p2_exact_count_required"
    docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
  fi

  local dps
  local rss
  local disk
  dps=$(awk -v c="$NDOCS" -v a="$t0" -v b="$t1" 'BEGIN{printf "%.0f", c/(b-a)}')
  rss=$(sample_rss "$CID")
  # disque : du du volume de données côté hôte (via alpine, l'image moteur n'a pas de shell)
  disk=$(docker run --rm $AUXCAP -v "fairab-vol-$ENGINE:/d" alpine:3 du -sm /d 2>/dev/null | awk '{print $1}')
  disk=${disk:-?}

  # ---- 2a. ventilation disque (surch uniquement) + vérif réclamation post-merge ----
  # Familles de fichiers connues (cf crates/surch-index/postings.rs, document_index.rs,
  # surch-api/state.rs::source_store) + comparaison au nb de segments VIVANTS déclaré par la
  # gauge surch_index_segment_count (/_prometheus_metrics) : si files_postings_count >
  # segment_count, un Arc<Segment> est retenu par un registre après merge/Drop -> fichier(s)
  # orphelin(s) invisibles à un simple comptage de segments logiques. null côté ES (pas de
  # gauge segment_count ; le disque agrégé est déjà couvert par disk_mib ci-dessus).
  local disk_bytes_postings="null"
  local disk_bytes_subfields="null"
  local disk_bytes_source="null"
  local disk_bytes_fst_merge="null"
  local disk_bytes_other="null"
  local disk_bytes_total="null"
  local disk_files_total="null"
  local files_postings_count="null"
  local segment_count="null"
  local disk_ventilation_valid="null"
  local disk_ventilation_reason="null"
  if [ "$ENGINE" = "surch" ]; then
    local vent_listing
    local vent_rc
    # Le parcours est RÉCURSIF (`find -type f`) : la somme des composants est
    # exhaustive par construction, donc réconciliable avec le `du -sm` du même
    # volume. L'ancien `for f in *` ignorait tout sous-répertoire et pouvait
    # rendre une ventilation muette sur une part du disque.
    # `%b * 512` = octets réellement OCCUPÉS (pas la taille apparente : les
    # stores sont préalloués/creux -> `stat %s` surestime, cf gate 1,36M :
    # 1375 Mio apparents vs 1040 `du`).
    vent_listing=$(docker run --rm $AUXCAP -v "fairab-vol-$ENGINE:/d" alpine:3 sh -c '
      cd /d || exit 1
      find . -type f | while IFS= read -r f; do
        blk=$(stat -c "%b" "$f" 2>/dev/null) || blk=""
        [ -n "$blk" ] || exit 1
        printf "%s %s\n" "$(( blk * 512 ))" "${f##*/}"
      done' 2>/dev/null)
    vent_rc=$?
    if [ "$vent_rc" -ne 0 ]; then
      DISK_VENT_VALID=false
      DISK_VENT_REASON="disk_ventilation_listing_failed"
      DISK_VENT_POSTINGS=0; DISK_VENT_SUBFIELDS=0; DISK_VENT_SOURCE=0
      DISK_VENT_FST_MERGE=0; DISK_VENT_OTHER=0; DISK_VENT_TOTAL=0
      DISK_VENT_FILES=0; DISK_VENT_POSTINGS_FILES=0
    else
      disk_ventilation_classify "$vent_listing" "$disk"
    fi
    disk_bytes_postings=$DISK_VENT_POSTINGS
    disk_bytes_subfields=$DISK_VENT_SUBFIELDS
    disk_bytes_source=$DISK_VENT_SOURCE
    disk_bytes_fst_merge=$DISK_VENT_FST_MERGE
    disk_bytes_other=$DISK_VENT_OTHER
    disk_bytes_total=$DISK_VENT_TOTAL
    disk_files_total=$DISK_VENT_FILES
    files_postings_count=$DISK_VENT_POSTINGS_FILES
    disk_ventilation_valid="$DISK_VENT_VALID"
    [ -n "$DISK_VENT_REASON" ] && disk_ventilation_reason="\"$DISK_VENT_REASON\""
    segment_count=$(docker run --rm $AUXCAP --network "$NET" curlimages/curl:8.10.1 --fail-with-body --silent --show-error "$BASE/_prometheus_metrics" 2>/dev/null | awk '/^surch_index_segment_count\{/{print $NF; exit}')
    [ -z "$segment_count" ] && segment_count="null"
  fi
  if [ "$P2_MEASURE" = "1" ]; then
    local p2_index_snapshot
    local p2_index_segments
    p2_index_snapshot="$OUT_DIR/$ENGINE.p2.prom.index_ready.prom"
    if ! p2_snapshot_metrics "$BASE" "$p2_index_snapshot" index_ready; then
      err "$ENGINE : P2 métriques initiales invalides : $P2_METRICS_REASON"
      record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "${P2_METRICS_REASON:-p2_index_prometheus_invalid}"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
    fi
    if ! p2_capture_telemetry "$CID" index_ready snapshot "$p2_index_snapshot"; then
      err "$ENGINE : P2 télémétrie index_ready invalide : $P2_METRICS_REASON"
      record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "${P2_METRICS_REASON:-p2_index_telemetry_invalid}"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
    fi
    p2_index_segments=$(p2_metric_value surch_index_segment_count "$p2_index_snapshot") || p2_index_segments=""
    if ! p2_segment_value_valid "${p2_index_segments:-invalid}"; then
      err "$ENGINE : P2 segments invalides : $p2_index_segments (gate $P2_SEGMENT_GATE/$P2_REQUIRED_SEGMENTS)"
      record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "p2_segment_count_invalid_${p2_index_segments:-missing}"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
    fi
    segment_count="$p2_index_segments"
  fi

  # Sondes L2 : les séries client et moteur restent séparées pour bootstrap/
  # IC95. La sonde fixe utilise le champ configuré, donc `NOM` sur le mapping
  # 28M et non l'ancien `nom` zéro-hit.
  local fixed_raw="$OUT_DIR/$ENGINE.lat_fixed_client_s"
  local fixed_took_raw="$OUT_DIR/$ENGINE.lat_fixed_took_ms"
  local fixed_overhead_raw="$OUT_DIR/$ENGINE.lat_fixed_probe_overhead_ms"
  local random_raw="$OUT_DIR/$ENGINE.lat_rand_client_s"
  local random_took_raw="$OUT_DIR/$ENGINE.lat_rand_took_ms"
  local random_overhead_raw="$OUT_DIR/$ENGINE.lat_rand_probe_overhead_ms"
  local no_source_raw="$OUT_DIR/$ENGINE.lat_no_source_client_s"
  local no_source_took_raw="$OUT_DIR/$ENGINE.lat_no_source_took_ms"
  local no_source_overhead_raw="$OUT_DIR/$ENGINE.lat_no_source_probe_overhead_ms"
  local match_control_raw="$OUT_DIR/$ENGINE.p2.match_control_client_s"
  local match_control_took_raw="$OUT_DIR/$ENGINE.p2.match_control_took_ms"
  local match_control_overhead_raw="$OUT_DIR/$ENGINE.p2.match_control_probe_overhead_ms"
  local warm_match_bodies="$OUT_DIR/$ENGINE.p2.warm_match_bodies.ndjson"
  local warm_bool_bodies="$OUT_DIR/$ENGINE.p2.warm_bool_bodies.ndjson"
  # Nombre de corps `match` de la sonde aléatoire, et BORNE BASSE des corps que
  # le chemin C2 doit servir (NOM mono-token après asciifolding + lowercase).
  # Hors protocole P2, les NOM viennent du corpus brut : « DE LA CROIX » ou
  # « LE GALL » y sont multi-token et déclinent légitimement. L'attente C2 y est
  # donc un ENCADREMENT, jamais une égalité inventée.
  local probe_random_match_requests=0
  local probe_random_mono_lower_bound=0
  if [ "$P2_MEASURE" != "1" ] && [ "$C2_STREAM_ENABLED" = true ]; then
    probe_random_match_requests=$(grep -c '"query":{"match"' "$PROBE_BODIES" 2>/dev/null || true)
    probe_random_match_requests=${probe_random_match_requests:-0}
    probe_random_mono_lower_bound=$(probe_mono_token_match_count "$PROBE_BODIES" "$PROBE_FIELD_NOM")
    probe_random_mono_lower_bound=${probe_random_mono_lower_bound:-0}
  fi
  local warm_match_raw="$OUT_DIR/$ENGINE.p2.warm_match_client_s"
  local warm_match_took_raw="$OUT_DIR/$ENGINE.p2.warm_match_took_ms"
  local warm_match_overhead_raw="$OUT_DIR/$ENGINE.p2.warm_match_probe_overhead_ms"
  local source_fetch_profile_enabled=false
  local source_fetch_profile_valid=true
  local source_fetch_profile_reason=""
  local source_fetch_before_fixed="null"
  local source_fetch_after_fixed="null"
  local source_fetch_after_random="null"
  local source_fetch_after_no_source="null"
  local source_fetch_after_cold="null"
  local source_fetch_fixed_delta="null"
  local source_fetch_random_delta="null"
  local source_fetch_no_source_delta="null"
  local source_fetch_cold_delta="null"
  local source_fetch_random_hydrated_8plus_requests="null"
  local source_fetch_random_hydrated_8plus_gate="null"
  local source_fetch_random_worker_participations="null"
  local source_fetch_profile_snapshot="null"
  local source_fetch_fixed_jsonl="null"
  local source_fetch_random_jsonl="null"
  local source_fetch_no_source_jsonl="null"
  local source_fetch_cold_jsonl="null"
  local source_fetch_profile_previous=0
  if [ "$ENGINE" = "surch" ] && [ "$SURCH_SOURCE_FETCH_PROFILE" = "1" ]; then
    source_fetch_profile_enabled=true
    source_fetch_before_fixed="$OUT_DIR/$ENGINE.source_fetch.before_fixed.prom"
    source_fetch_after_fixed="$OUT_DIR/$ENGINE.source_fetch.after_fixed.prom"
    source_fetch_after_random="$OUT_DIR/$ENGINE.source_fetch.after_random.prom"
    source_fetch_after_no_source="$OUT_DIR/$ENGINE.source_fetch.after_no_source.prom"
    source_fetch_after_cold="$OUT_DIR/$ENGINE.source_fetch.after_cold.prom"
    source_fetch_fixed_delta="$OUT_DIR/$ENGINE.source_fetch.fixed.delta.prom"
    source_fetch_random_delta="$OUT_DIR/$ENGINE.source_fetch.random.delta.prom"
    source_fetch_no_source_delta="$OUT_DIR/$ENGINE.source_fetch.no_source.delta.prom"
    source_fetch_cold_delta="$OUT_DIR/$ENGINE.source_fetch.cold.delta.prom"
    source_fetch_profile_snapshot="$OUT_DIR/$ENGINE.source_fetch.profile.snapshot.jsonl"
    source_fetch_fixed_jsonl="$OUT_DIR/$ENGINE.source_fetch.fixed.jsonl"
    source_fetch_random_jsonl="$OUT_DIR/$ENGINE.source_fetch.random.jsonl"
    source_fetch_no_source_jsonl="$OUT_DIR/$ENGINE.source_fetch.no_source.jsonl"
    source_fetch_cold_jsonl="$OUT_DIR/$ENGINE.source_fetch.cold.jsonl"
    if ! snapshot_source_fetch_metrics "$BASE" "$source_fetch_before_fixed" before_fixed 0; then
      source_fetch_profile_valid=false
      source_fetch_profile_reason="$SOURCE_FETCH_SCRAPE_REASON"
    fi
  fi
  if [ "$P2_MEASURE" = "1" ]; then
    if ! p2_extract_warm_bodies "$P2_WARM_BODIES" "$warm_match_bodies" 1 "$P2_WARM_TERM_COUNT" \
       || ! p2_capture_phase "$BASE" warm_match "$warm_match_bodies" "$warm_match_raw" "$warm_match_took_raw" "$warm_match_overhead_raw" "$P2_WARM_TERM_COUNT" 0 "$P2_WARM_TERM_COUNT"; then
      err "$ENGINE : chauffe match P2 invalide : $PROBE_CAPTURE_REASON"
      record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$PROBE_CAPTURE_REASON"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
    fi
    p2_split_and_stat_phase warm_match "$warm_match_raw" "$warm_match_took_raw" "$warm_match_overhead_raw" 0 "$P2_WARM_TERM_COUNT" || {
      err "$ENGINE : statistiques P2 warm_match invalides"; record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "p2_warm_match_stats_invalid"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1;
    }
    if ! p2_capture_phase "$BASE" match_control "$P2_MATCH_CONTROL_SIZE10_BODIES" "$match_control_raw" "$match_control_took_raw" "$match_control_overhead_raw" "$P2_PAIR_COUNT" 0 "$P2_PAIR_COUNT"; then
      err "$ENGINE : témoin match autonome invalide : $PROBE_CAPTURE_REASON"
      record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$PROBE_CAPTURE_REASON"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
    fi
    p2_split_and_stat_phase match_control "$match_control_raw" "$match_control_took_raw" "$match_control_overhead_raw" 0 "$P2_PAIR_COUNT" || {
      err "$ENGINE : statistiques P2 match_control invalides"; record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "p2_match_control_stats_invalid"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1;
    }
  fi
  c2_phase_begin "$BASE" fixed || {
    err "$ENGINE : preuve C2 impossible avant la sonde fixe : $C2_STREAM_RUN_REASON"
    record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$C2_STREAM_RUN_REASON"
    docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
  }
  c1_phase_begin "$BASE" fixed || err "$ENGINE : scrape C1 indisponible avant la sonde fixe : $C1_ACTIVATION_RUN_REASON"
  if [ "$P2_MEASURE" = "1" ]; then
    if ! p2_extract_warm_bodies "$P2_WARM_BODIES" "$warm_bool_bodies" "$(( P2_WARM_TERM_COUNT + 1 ))" "$P2_WARM_TERM_COUNT"; then
      PROBE_CAPTURE_REASON="warm_bool_bodies_extract_failed"
      err "$ENGINE : chauffe bool P2 invalide : $PROBE_CAPTURE_REASON"
      record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$PROBE_CAPTURE_REASON"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
    fi
    p2_capture_phase "$BASE" warm_bool "$warm_bool_bodies" "$fixed_raw" "$fixed_took_raw" "$fixed_overhead_raw" "$P2_WARM_TERM_COUNT" "$P2_WARM_TERM_COUNT" 0
  else
    capture_probe_samples "$BASE" "$PROBE_FIXED_BODIES" "$fixed_raw" "$fixed_took_raw" "$fixed_overhead_raw" "$PROBE_REQUESTS" fixed
  fi
  if [ "$?" -ne 0 ]; then
    err "$ENGINE : chauffe bool invalide : $PROBE_CAPTURE_REASON"
    record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$PROBE_CAPTURE_REASON"
    docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
  fi
  # Sonde fixe : `PROBE_FIXED_TERM` est validé mono-token ASCII au préflight,
  # l'attente C2 y est donc EXACTE. C'est la seule phase hors protocole P2 dans
  # ce cas, et c'est elle qui tranche un déclin GLOBAL du chemin streamé — le
  # plafond d'intégrité P2 est une propriété de l'index, pas du terme.
  c2_phase_end "$BASE" fixed "$PROBE_REQUESTS" "$PROBE_REQUESTS" true || {
    err "$ENGINE : preuve C2 invalide sur la sonde fixe : $C2_STREAM_RUN_REASON"
    record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$C2_STREAM_RUN_REASON"
    docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
  }
  c1_phase_end "$BASE" fixed || err "$ENGINE : preuve C1 invalide sur la sonde fixe : $C1_ACTIVATION_RUN_REASON"
  if [ "$P2_MEASURE" != "1" ] \
     && ! probe_publish_form_stats fixed "$PROBE_FIXED_BODIES" "$fixed_raw" "$fixed_took_raw" "$fixed_overhead_raw" "$PROBE_REQUESTS"; then
    PROBE_FORM_STATS_RUN_VALID=false
    PROBE_FORM_STATS_RUN_REASON="${PROBE_FORM_STATS_REASON:-fixed_form_stats_invalid}"
  fi
  local lat50
  local lat95
  local lat99
  local lat_fixed_took50
  local lat_fixed_took95
  local lat_fixed_took99
  local lat_fixed_probe50
  local lat_fixed_probe95
  local lat_fixed_probe99
  read -r lat50 lat95 lat99 < <(probe_quantiles "$fixed_raw" 1000)
  read -r lat_fixed_took50 lat_fixed_took95 lat_fixed_took99 < <(probe_quantiles "$fixed_took_raw" 1)
  read -r lat_fixed_probe50 lat_fixed_probe95 lat_fixed_probe99 < <(probe_quantiles "$fixed_overhead_raw" 1)
  if [ "$P2_MEASURE" = "1" ]; then
    p2_split_and_stat_phase warm_bool "$fixed_raw" "$fixed_took_raw" "$fixed_overhead_raw" "$P2_WARM_TERM_COUNT" 0 || {
      err "$ENGINE : statistiques P2 warm_bool invalides"; record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "p2_warm_bool_stats_invalid"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1;
    }
  fi
  if [ "$source_fetch_profile_enabled" = true ]; then
    if ! snapshot_source_fetch_metrics "$BASE" "$source_fetch_after_fixed" after_fixed 1; then
      source_fetch_profile_valid=false
      source_fetch_profile_reason="${source_fetch_profile_reason:-$SOURCE_FETCH_SCRAPE_REASON}"
    fi
    source_fetch_phase_delta "$source_fetch_before_fixed" "$source_fetch_after_fixed" "$source_fetch_fixed_delta"
    if ! source_fetch_export_phase "$CID" "$SURCH_SOURCE_FETCH_PROFILE_FILE" "$source_fetch_profile_snapshot" "$source_fetch_fixed_jsonl" fixed "$source_fetch_profile_previous" \
       || ! source_fetch_artifact_matches_delta "$source_fetch_fixed_delta" "$source_fetch_fixed_jsonl"; then
      source_fetch_profile_valid=false
      source_fetch_profile_reason="${SOURCE_FETCH_ARTIFACT_REASON:-fixed_profile_jsonl_counter_mismatch}"
    else
      source_fetch_profile_previous=$((source_fetch_profile_previous + SOURCE_FETCH_ARTIFACT_RECORDS))
    fi
  fi
  c2_phase_begin "$BASE" random || {
    err "$ENGINE : preuve C2 impossible avant la sonde aléatoire : $C2_STREAM_RUN_REASON"
    record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$C2_STREAM_RUN_REASON"
    docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
  }
  c1_phase_begin "$BASE" random || err "$ENGINE : scrape C1 indisponible avant la sonde aléatoire : $C1_ACTIVATION_RUN_REASON"
  if [ "$P2_MEASURE" = "1" ]; then
    p2_capture_phase "$BASE" bool_size10 "$P2_BOOL_SIZE10_BODIES" "$random_raw" "$random_took_raw" "$random_overhead_raw" "$P2_PAIR_COUNT" "$P2_PAIR_COUNT" 0
  else
    capture_probe_samples "$BASE" "$PROBE_BODIES" "$random_raw" "$random_took_raw" "$random_overhead_raw" "$PROBE_REQUESTS" random
  fi
  if [ "$?" -ne 0 ]; then
    err "$ENGINE : bool.must size:10 invalide : $PROBE_CAPTURE_REASON"
    record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$PROBE_CAPTURE_REASON"
    docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
  fi
  c2_phase_end "$BASE" random "$probe_random_match_requests" "$probe_random_mono_lower_bound" false || {
    err "$ENGINE : preuve C2 invalide sur la sonde aléatoire : $C2_STREAM_RUN_REASON"
    record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$C2_STREAM_RUN_REASON"
    docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
  }
  c1_phase_end "$BASE" random || err "$ENGINE : preuve C1 invalide sur la sonde aléatoire : $C1_ACTIVATION_RUN_REASON"
  if [ "$P2_MEASURE" != "1" ] \
     && ! probe_publish_form_stats random "$PROBE_BODIES" "$random_raw" "$random_took_raw" "$random_overhead_raw" "$PROBE_REQUESTS"; then
    PROBE_FORM_STATS_RUN_VALID=false
    PROBE_FORM_STATS_RUN_REASON="${PROBE_FORM_STATS_REASON:-random_form_stats_invalid}"
  fi
  local latr50
  local latr95
  local latr99
  local lat_rand_took50
  local lat_rand_took95
  local lat_rand_took99
  local lat_rand_probe50
  local lat_rand_probe95
  local lat_rand_probe99
  read -r latr50 latr95 latr99 < <(probe_quantiles "$random_raw" 1000)
  read -r lat_rand_took50 lat_rand_took95 lat_rand_took99 < <(probe_quantiles "$random_took_raw" 1)
  read -r lat_rand_probe50 lat_rand_probe95 lat_rand_probe99 < <(probe_quantiles "$random_overhead_raw" 1)
  if [ "$P2_MEASURE" = "1" ]; then
    p2_split_and_stat_phase bool_size10 "$random_raw" "$random_took_raw" "$random_overhead_raw" "$P2_PAIR_COUNT" 0 || {
      err "$ENGINE : statistiques P2 bool_size10 invalides"; record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "p2_bool_size10_stats_invalid"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1;
    }
  fi
  if [ "$source_fetch_profile_enabled" = true ]; then
    if ! snapshot_source_fetch_metrics "$BASE" "$source_fetch_after_random" after_random 1; then
      source_fetch_profile_valid=false
      source_fetch_profile_reason="${source_fetch_profile_reason:-$SOURCE_FETCH_SCRAPE_REASON}"
    fi
    source_fetch_phase_delta "$source_fetch_after_fixed" "$source_fetch_after_random" "$source_fetch_random_delta"
    if ! source_fetch_export_phase "$CID" "$SURCH_SOURCE_FETCH_PROFILE_FILE" "$source_fetch_profile_snapshot" "$source_fetch_random_jsonl" random "$source_fetch_profile_previous" \
       || ! source_fetch_artifact_matches_delta "$source_fetch_random_delta" "$source_fetch_random_jsonl"; then
      source_fetch_profile_valid=false
      source_fetch_profile_reason="${SOURCE_FETCH_ARTIFACT_REASON:-random_profile_jsonl_counter_mismatch}"
    else
      source_fetch_profile_previous=$((source_fetch_profile_previous + SOURCE_FETCH_ARTIFACT_RECORDS))
    fi
    source_fetch_random_hydrated_8plus_requests=$(source_fetch_random_hydrated_eight_plus "$source_fetch_random_jsonl")
    source_fetch_random_worker_participations=$(source_fetch_counter_total "$source_fetch_random_delta" surch_source_fetch_workers_total)
    if [ "$source_fetch_random_hydrated_8plus_requests" -gt 0 ]; then
      source_fetch_random_hydrated_8plus_gate="pass"
    else
      source_fetch_random_hydrated_8plus_gate="fail"
      source_fetch_profile_valid=false
      source_fetch_profile_reason="${source_fetch_profile_reason:-random_hydrated_8plus_absent}"
    fi
  fi
  c2_phase_begin "$BASE" no_source || {
    err "$ENGINE : preuve C2 impossible avant le témoin size:0 : $C2_STREAM_RUN_REASON"
    record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$C2_STREAM_RUN_REASON"
    docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
  }
  c1_phase_begin "$BASE" no_source || err "$ENGINE : scrape C1 indisponible avant le témoin size:0 : $C1_ACTIVATION_RUN_REASON"
  if [ "$P2_MEASURE" = "1" ]; then
    p2_capture_phase "$BASE" bool_size0 "$P2_BOOL_SIZE0_BODIES" "$no_source_raw" "$no_source_took_raw" "$no_source_overhead_raw" "$P2_PAIR_COUNT" "$P2_PAIR_COUNT" 0
  else
    capture_probe_samples "$BASE" "$PROBE_CONTROL_BODIES" "$no_source_raw" "$no_source_took_raw" "$no_source_overhead_raw" "$PROBE_REQUESTS" no_source
  fi
  if [ "$?" -ne 0 ]; then
    err "$ENGINE : bool.must size:0 invalide : $PROBE_CAPTURE_REASON"
    record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$PROBE_CAPTURE_REASON"
    docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
  fi
  # `size:0` incrémente aussi le compteur C2 : `single_term_match_topk` rend
  # `(vide, total)` AVANT toute lecture de bloc quand `limit == 0`, et le
  # compteur est incrémenté sur ce retour (search.rs:2469-2471).
  c2_phase_end "$BASE" no_source "$probe_random_match_requests" "$probe_random_mono_lower_bound" false || {
    err "$ENGINE : preuve C2 invalide sur le témoin size:0 : $C2_STREAM_RUN_REASON"
    record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$C2_STREAM_RUN_REASON"
    docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
  }
  c1_phase_end "$BASE" no_source || err "$ENGINE : preuve C1 invalide sur le témoin size:0 : $C1_ACTIVATION_RUN_REASON"
  if [ "$P2_MEASURE" != "1" ] \
     && ! probe_publish_form_stats no_source "$PROBE_CONTROL_BODIES" "$no_source_raw" "$no_source_took_raw" "$no_source_overhead_raw" "$PROBE_REQUESTS"; then
    PROBE_FORM_STATS_RUN_VALID=false
    PROBE_FORM_STATS_RUN_REASON="${PROBE_FORM_STATS_REASON:-no_source_form_stats_invalid}"
  fi
  local latn50
  local latn95
  local latn99
  local lat_no_source_took50
  local lat_no_source_took95
  local lat_no_source_took99
  local lat_no_source_probe50
  local lat_no_source_probe95
  local lat_no_source_probe99
  read -r latn50 latn95 latn99 < <(probe_quantiles "$no_source_raw" 1000)
  read -r lat_no_source_took50 lat_no_source_took95 lat_no_source_took99 < <(probe_quantiles "$no_source_took_raw" 1)
  read -r lat_no_source_probe50 lat_no_source_probe95 lat_no_source_probe99 < <(probe_quantiles "$no_source_overhead_raw" 1)
  if [ "$P2_MEASURE" = "1" ]; then
    p2_split_and_stat_phase bool_size0 "$no_source_raw" "$no_source_took_raw" "$no_source_overhead_raw" "$P2_PAIR_COUNT" 0 || {
      err "$ENGINE : statistiques P2 bool_size0 invalides"; record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "p2_bool_size0_stats_invalid"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1;
    }
  fi
  if [ "$source_fetch_profile_enabled" = true ]; then
    if ! snapshot_source_fetch_metrics "$BASE" "$source_fetch_after_no_source" after_no_source 1; then
      source_fetch_profile_valid=false
      source_fetch_profile_reason="${source_fetch_profile_reason:-$SOURCE_FETCH_SCRAPE_REASON}"
    fi
    source_fetch_phase_delta "$source_fetch_after_random" "$source_fetch_after_no_source" "$source_fetch_no_source_delta"
    if ! source_fetch_export_phase "$CID" "$SURCH_SOURCE_FETCH_PROFILE_FILE" "$source_fetch_profile_snapshot" "$source_fetch_no_source_jsonl" no_source "$source_fetch_profile_previous" \
       || ! source_fetch_artifact_matches_delta "$source_fetch_no_source_delta" "$source_fetch_no_source_jsonl"; then
      source_fetch_profile_valid=false
      source_fetch_profile_reason="${SOURCE_FETCH_ARTIFACT_REASON:-no_source_profile_jsonl_counter_mismatch}"
    else
      source_fetch_profile_previous=$((source_fetch_profile_previous + SOURCE_FETCH_ARTIFACT_RECORDS))
    fi
    if ! source_fetch_no_source_delta_is_zero "$source_fetch_no_source_delta"; then
      source_fetch_profile_valid=false
      source_fetch_profile_reason="${source_fetch_profile_reason:-size_zero_hydration_delta_nonzero}"
    fi
  fi

  # MARTIN demeure un contrôle secondaire. Il est volontairement exécuté
  # après les cinq phases causales : il ne peut ni préchauffer le témoin
  # autonome, ni servir de substitut à ce témoin.
  if [ "$P2_MEASURE" = "1" ]; then
    if ! p2_capture_phase "$BASE" fixed_martin "$PROBE_FIXED_BODIES" "$fixed_raw" "$fixed_took_raw" "$fixed_overhead_raw" "$P2_PAIR_COUNT" 0 "$P2_PAIR_COUNT"; then
      err "$ENGINE : contrôle secondaire MARTIN invalide : $PROBE_CAPTURE_REASON"
      record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$PROBE_CAPTURE_REASON"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
    fi
    read -r lat50 lat95 lat99 < <(probe_quantiles "$fixed_raw" 1000)
    read -r lat_fixed_took50 lat_fixed_took95 lat_fixed_took99 < <(probe_quantiles "$fixed_took_raw" 1)
    read -r lat_fixed_probe50 lat_fixed_probe95 lat_fixed_probe99 < <(probe_quantiles "$fixed_overhead_raw" 1)
    p2_split_and_stat_phase fixed_martin "$fixed_raw" "$fixed_took_raw" "$fixed_overhead_raw" 0 "$P2_PAIR_COUNT" || {
      err "$ENGINE : statistiques P2 fixed_martin invalides"; record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "p2_fixed_martin_stats_invalid"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1;
    }
    if [ "$P2_REPLAY_MIX_5050" = "1" ]; then
      local replay_raw="$OUT_DIR/$ENGINE.p2.replay_mix_5050_client_s"
      local replay_took_raw="$OUT_DIR/$ENGINE.p2.replay_mix_5050_took_ms"
      local replay_overhead_raw="$OUT_DIR/$ENGINE.p2.replay_mix_5050_probe_overhead_ms"
      if ! p2_capture_phase "$BASE" replay_mix_5050 "$P2_REPLAY_MIX_5050_BODIES" "$replay_raw" "$replay_took_raw" "$replay_overhead_raw" "$(( 2 * P2_PAIR_COUNT ))" "$P2_PAIR_COUNT" "$P2_PAIR_COUNT"; then
        err "$ENGINE : replay 50/50 optionnel invalide : $PROBE_CAPTURE_REASON"
        record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$PROBE_CAPTURE_REASON"
        docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
      fi
      p2_split_and_stat_phase replay_mix_5050 "$replay_raw" "$replay_took_raw" "$replay_overhead_raw" "$P2_PAIR_COUNT" "$P2_PAIR_COUNT" || {
        err "$ENGINE : statistiques P2 replay_mix_5050 invalides"; record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "p2_replay_mix_5050_stats_invalid"
        docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1;
      }
    fi
  fi

  # ---- 1c. sonde COLD : 50 requêtes, reclaim vérifié AVANT chacune ----
  # Une unique éviction avant 1 000 requêtes se réchauffait et ne mesurait pas
  # un accès froid. Le protocole L2 garde au plus COLD_PROBE_REQUESTS corps
  # random, et invalide toute série où un reclaim n'est pas vérifié.
  local latc50="null"
  local latc95="null"
  local latc99="null"
  local lat_cold_took50="null"
  local lat_cold_took95="null"
  local lat_cold_took99="null"
  local lat_cold_probe50="null"
  local lat_cold_probe95="null"
  local lat_cold_probe99="null"
  local cold_attempted=false
  local cold_ok=false
  local cold_skip_reason=""
  local cold_method=""
  local cold_raw="$OUT_DIR/$ENGINE.lat_cold_client_s"
  local cold_took_raw="$OUT_DIR/$ENGINE.lat_cold_took_ms"
  local cold_overhead_raw="$OUT_DIR/$ENGINE.lat_cold_probe_overhead_ms"
  local cold_reclaimed_requests=0
  local cold_bodies=""
  local cold_match_requests=0
  local cold_mono_lower_bound=0
  local cold_reclaim_audit="$OUT_DIR/$ENGINE.cold_reclaim.tsv"
  local cold_reclaim_audit_records=0
  local p2_cold_before=""
  local p2_cold_after=""
  local p2_cold_responses_raw=""
  local p2_cold_responses_canonical=""
  local p2_cold_phase_valid=true
  local p2_cold_metrics_ready=true
  local p2_cold_cpu_before=""
  local p2_cold_cpu_after=""
  local p2_cold_cpu_steal_percent="null"
  local p2_cold_cpu_steal_within_limit=false
  local p2_cold_cpu_steal_reason=""
  : > "$cold_reclaim_audit"
  if [ "$P2_MEASURE" = "1" ]; then
    p2_cold_before="$OUT_DIR/$ENGINE.p2.prom.cold.before.prom"
    p2_cold_after="$OUT_DIR/$ENGINE.p2.prom.cold.after.prom"
    p2_cold_responses_raw="$OUT_DIR/$ENGINE.p2.responses.cold.raw.ndjson"
    p2_cold_responses_canonical="$OUT_DIR/$ENGINE.p2.responses.cold.canonical.ndjson"
  fi
  local mem_anon_warm="null"
  local mem_file_warm="null"
  local mem_anon_cold="null"
  local mem_file_cold="null"
  local full_id
  local cg_scope
  local reclaim_path
  local stat_path
  local current_path
  local reclaim_writer=""
  full_id=$(docker inspect -f '{{.Id}}' "$CID" 2>/dev/null)
  cg_scope="/sys/fs/cgroup/system.slice/docker-${full_id}.scope"
  reclaim_path="$cg_scope/memory.reclaim"
  stat_path="$cg_scope/memory.stat"
  current_path="$cg_scope/memory.current"
  if [ -r "$stat_path" ]; then
    local v
    v=$(awk '/^anon /{print $2}' "$stat_path" 2>/dev/null); [ -n "$v" ] && mem_anon_warm="$v"
    v=$(awk '/^file /{print $2}' "$stat_path" 2>/dev/null); [ -n "$v" ] && mem_file_warm="$v"
  fi
  if [ "$COLD_PROBE" != "1" ]; then
    cold_skip_reason="cold_probe_disabled"
  elif [ ! -r "$stat_path" ] || [ ! -r "$current_path" ]; then
    cold_skip_reason="cgroup_memory_stat_unreadable"
  elif [ ! -e "$reclaim_path" ]; then
    # `memory.reclaim` n'existe qu'à partir de Linux 5.19 (la VM tournait sous
    # 5.15 : le fichier était purement ABSENT, pas interdit). Ce n'est ni un
    # défaut de droits ni un défaut du moteur : le RÉGIME FROID N'EST PAS
    # MESURABLE sur cet hôte. Cela invalide l'axe froid, et lui seul.
    cold_skip_reason="cgroup_memory_reclaim_absent_kernel_lt_5_19"
  elif [ -w "$reclaim_path" ]; then
    reclaim_writer="direct"
  elif sudo -n test -w "$reclaim_path" >/dev/null 2>&1; then
    reclaim_writer="sudo"
  else
    cold_skip_reason="cgroup_memory_reclaim_unwritable"
  fi
  if [ -n "$reclaim_writer" ]; then
    cold_attempted=true
    c2_phase_begin "$BASE" cold || {
      err "$ENGINE : preuve C2 impossible avant la sonde froide : $C2_STREAM_RUN_REASON"
      record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$C2_STREAM_RUN_REASON"
      docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
    }
    c1_phase_begin "$BASE" cold || err "$ENGINE : scrape C1 indisponible avant la sonde froide : $C1_ACTIVATION_RUN_REASON"
    if [ "$P2_MEASURE" = "1" ]; then
      p2_cold_cpu_before=$(p2_cpu_stat 2>/dev/null || true)
      if ! p2_snapshot_metrics "$BASE" "$p2_cold_before" cold_before; then
        # Un scrape cold indisponible décrit seulement ce diagnostic L2 ; il
        # n'altère ni les quatre séries chaudes ni leurs preuves A/B.
        p2_cold_metrics_ready=false
        cold_skip_reason="${P2_METRICS_REASON:-p2_cold_before_invalid}"
      fi
      capture_cold_samples "$BASE" "$PROBE_BODIES" "$cold_raw" "$cold_took_raw" "$cold_overhead_raw" "$cold_reclaim_audit" "$reclaim_path" "$stat_path" "$current_path" "$reclaim_writer" "$COLD_PROBE_REQUESTS" "$p2_cold_responses_raw"
    else
      capture_cold_samples "$BASE" "$PROBE_BODIES" "$cold_raw" "$cold_took_raw" "$cold_overhead_raw" "$cold_reclaim_audit" "$reclaim_path" "$stat_path" "$current_path" "$reclaim_writer" "$COLD_PROBE_REQUESTS"
    fi
    if [ "$?" -eq 0 ]; then
      cold_ok=true
      cold_method="memory_reclaim_file_target_verified_each_request"
      cold_reclaimed_requests="$COLD_CAPTURE_COMPLETED"
      read -r latc50 latc95 latc99 < <(probe_quantiles "$cold_raw" 1000)
      read -r lat_cold_took50 lat_cold_took95 lat_cold_took99 < <(probe_quantiles "$cold_took_raw" 1)
      read -r lat_cold_probe50 lat_cold_probe95 lat_cold_probe99 < <(probe_quantiles "$cold_overhead_raw" 1)
    else
      cold_skip_reason="${COLD_CAPTURE_REASON:-cold_capture_failed}"
      cold_reclaimed_requests="$COLD_CAPTURE_COMPLETED"
    fi
    if [ "$cold_ok" = true ]; then
      # La sonde froide rejoue les COLD_PROBE_REQUESTS PREMIERS corps de la
      # sonde aléatoire : son vecteur de formes et ses bornes C2 sont donc ceux
      # de ce préfixe, jamais ceux de la série complète.
      cold_bodies="$OUT_DIR/$ENGINE.cold_bodies.ndjson"
      if head -n "$COLD_PROBE_REQUESTS" "$PROBE_BODIES" > "$cold_bodies" \
         && [ "$(wc -l < "$cold_bodies" 2>/dev/null || echo 0)" -eq "$COLD_PROBE_REQUESTS" ]; then
        cold_match_requests=$(grep -c '"query":{"match"' "$cold_bodies" 2>/dev/null || true)
        cold_match_requests=${cold_match_requests:-0}
        if [ "$C2_STREAM_ENABLED" = true ]; then
          cold_mono_lower_bound=$(probe_mono_token_match_count "$cold_bodies" "$PROBE_FIELD_NOM")
          cold_mono_lower_bound=${cold_mono_lower_bound:-0}
        fi
        c2_phase_end "$BASE" cold "$cold_match_requests" "$cold_mono_lower_bound" false || {
          err "$ENGINE : preuve C2 invalide sur la sonde froide : $C2_STREAM_RUN_REASON"
          record_invalid_measurement "$ENGINE" "$cnt" "$indexed" "$item_err" "$C2_STREAM_RUN_REASON"
          docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1; return 1
        }
        c1_phase_end "$BASE" cold || err "$ENGINE : preuve C1 invalide sur la sonde froide : $C1_ACTIVATION_RUN_REASON"
        if [ "$P2_MEASURE" != "1" ] \
           && ! probe_publish_form_stats cold "$cold_bodies" "$cold_raw" "$cold_took_raw" "$cold_overhead_raw" "$COLD_PROBE_REQUESTS"; then
          PROBE_FORM_STATS_RUN_VALID=false
          PROBE_FORM_STATS_RUN_REASON="${PROBE_FORM_STATS_REASON:-cold_form_stats_invalid}"
        fi
      else
        PROBE_FORM_STATS_RUN_VALID=false
        PROBE_FORM_STATS_RUN_REASON="${PROBE_FORM_STATS_RUN_REASON:-cold_bodies_prefix_invalid}"
      fi
    fi
  fi
  [ -f "$cold_raw" ] || : > "$cold_raw"
  [ -f "$cold_took_raw" ] || : > "$cold_took_raw"
  [ -f "$cold_overhead_raw" ] || : > "$cold_overhead_raw"
  cold_reclaim_audit_records=$(wc -l < "$cold_reclaim_audit" 2>/dev/null); cold_reclaim_audit_records=${cold_reclaim_audit_records:-0}
  if [ "$cold_ok" = true ]; then
    # Une série n'est cold que si ses N reclamations ont toutes été vérifiées.
    if [ "$cold_reclaimed_requests" -ne "$COLD_PROBE_REQUESTS" ]; then
      cold_ok=false
      cold_skip_reason="reclaim_count_${cold_reclaimed_requests}_of_${COLD_PROBE_REQUESTS}"
    fi
    # `50` n'est plus codé en dur : l'effectif exigé est celui du protocole
    # déclaré, sinon COLD_PROBE_REQUESTS ne veut rien dire.
    if [ "$cold_reclaim_audit_records" -ne "$COLD_PROBE_REQUESTS" ]; then
      cold_ok=false
      cold_skip_reason="reclaim_audit_count_${cold_reclaim_audit_records}_of_${COLD_PROBE_REQUESTS}"
    fi
  fi
  # Degré de froideur RÉELLEMENT obtenu, tentative par tentative. Une sonde
  # froide dont on ignore la fraction évincée ne vaut rien : elle est publiée
  # dans la scorecard, valide ou pas.
  cold_reclaim_audit_summary "$cold_reclaim_audit" || true
  local cold_axis_valid=false
  local cold_axis_reason="null"
  if [ "$cold_ok" = true ]; then
    cold_axis_valid=true
  else
    cold_axis_reason="\"${cold_skip_reason:-cold_capture_failed}\""
    err "$ENGINE : AXE FROID INVALIDE — ${cold_skip_reason:-cold_capture_failed} (reclaims ${cold_reclaimed_requests}/${COLD_PROBE_REQUESTS}, audit ${cold_reclaim_audit_records} lignes, éviction min/p50/max ${COLD_AUDIT_EVICTED_MIN_PERCENT}/${COLD_AUDIT_EVICTED_P50_PERCENT}/${COLD_AUDIT_EVICTED_MAX_PERCENT} %, seuil pré-engagé ${COLD_RECLAIM_MIN_EVICTED_PERCENT} %). Les axes latence chaude, indexation et disque ne sont PAS affectés."
  fi
  if [ -r "$stat_path" ]; then
    local v2
    v2=$(awk '/^anon /{print $2}' "$stat_path" 2>/dev/null); [ -n "$v2" ] && mem_anon_cold="$v2"
    v2=$(awk '/^file /{print $2}' "$stat_path" 2>/dev/null); [ -n "$v2" ] && mem_file_cold="$v2"
  fi
  if [ "$P2_MEASURE" = "1" ]; then
    if [ "$cold_ok" != true ]; then
      p2_cold_phase_valid=false
      cold_skip_reason="${cold_skip_reason:-p2_cold_capture_failed}"
    elif [ "$p2_cold_metrics_ready" != true ]; then
      p2_cold_phase_valid=false
    elif ! jq -cS '{hits_total: .hits.total, max_score: .hits.max_score, hits: [.hits.hits[] | {_id: ._id, _score: ._score, _source: ._source}]}' \
        "$p2_cold_responses_raw" > "$p2_cold_responses_canonical" \
      || [ "$(wc -l < "$p2_cold_responses_canonical" 2>/dev/null || echo 0)" -ne 50 ]; then
      p2_cold_phase_valid=false
      cold_skip_reason="p2_cold_response_canonicalization_failed"
    elif ! p2_snapshot_metrics "$BASE" "$p2_cold_after" cold_after; then
      p2_cold_phase_valid=false
      cold_skip_reason="${P2_METRICS_REASON:-p2_cold_routing_invalid}"
    else
      p2_cold_cpu_after=$(p2_cpu_stat 2>/dev/null || true)
      if [ -n "$p2_cold_cpu_before" ] && [ -n "$p2_cold_cpu_after" ] \
         && p2_cpu_steal_percent "$p2_cold_cpu_before" "$p2_cold_cpu_after" >/dev/null 2>&1; then
        p2_cold_cpu_steal_percent=$(p2_cpu_steal_percent "$p2_cold_cpu_before" "$p2_cold_cpu_after")
        if p2_number_le "$p2_cold_cpu_steal_percent" "$P2_CPU_STEAL_MAX_PERCENT"; then
          p2_cold_cpu_steal_within_limit=true
        else
          p2_cold_cpu_steal_reason="cpu_steal_${p2_cold_cpu_steal_percent}_above_${P2_CPU_STEAL_MAX_PERCENT}"
        fi
      else
        p2_cold_cpu_steal_reason="cpu_steal_unreadable"
      fi
      if ! p2_write_phase_status cold 50 0 "$p2_cold_before" "$p2_cold_after" \
          "$p2_cold_cpu_steal_percent" "$p2_cold_cpu_steal_within_limit" "$p2_cold_cpu_steal_reason"; then
        p2_cold_phase_valid=false
        cold_skip_reason="${P2_PHASE_REASON:-p2_cold_routing_invalid}"
      fi
    fi
    if [ "$p2_cold_phase_valid" = true ] && ! p2_split_and_stat_phase cold "$cold_raw" "$cold_took_raw" "$cold_overhead_raw" 50 0; then
      p2_cold_phase_valid=false
      cold_skip_reason="p2_cold_stats_invalid"
    fi
  fi
  # Mode d'écriture `_source` déclaré, tel qu'il a été propagé au conteneur.
  # `null` = variable absente, donc défaut moteur (blocs) si la compression est
  # active ; `source_write_mode` porte le mode EFFECTIF, sans défaut implicite.
  local source_compress_mode_json="null"
  [ -n "$SURCH_SOURCE_COMPRESS_MODE" ] && source_compress_mode_json="\"$SURCH_SOURCE_COMPRESS_MODE\""
  local cold_skip_json="null"
  [ -n "$cold_skip_reason" ] && cold_skip_json="\"$cold_skip_reason\""
  local cold_method_json="null"
  [ -n "$cold_method" ] && cold_method_json="\"$cold_method\""

  if [ "$source_fetch_profile_enabled" = true ] && [ "$cold_ok" = true ]; then
    if ! snapshot_source_fetch_metrics "$BASE" "$source_fetch_after_cold" after_cold 1; then
      source_fetch_profile_valid=false
      source_fetch_profile_reason="${source_fetch_profile_reason:-$SOURCE_FETCH_SCRAPE_REASON}"
    fi
    source_fetch_phase_delta "$source_fetch_after_no_source" "$source_fetch_after_cold" "$source_fetch_cold_delta"
    if ! source_fetch_export_phase "$CID" "$SURCH_SOURCE_FETCH_PROFILE_FILE" "$source_fetch_profile_snapshot" "$source_fetch_cold_jsonl" cold "$source_fetch_profile_previous" \
       || ! source_fetch_artifact_matches_delta "$source_fetch_cold_delta" "$source_fetch_cold_jsonl"; then
      source_fetch_profile_valid=false
      source_fetch_profile_reason="${SOURCE_FETCH_ARTIFACT_REASON:-cold_profile_jsonl_counter_mismatch}"
    else
      source_fetch_profile_previous=$((source_fetch_profile_previous + SOURCE_FETCH_ARTIFACT_RECORDS))
    fi
  fi

  local measurement_valid=true
  local measurement_invalid_reason="null"
  # L'axe froid ne peut plus faire tomber les trois autres. Le gate historique
  # exigeait ici, `50` codé en dur et sans échappatoire (COLD_PROBE=0 échouait le
  # même test), une éviction intégrale du cache de pages qu'un hôte sans swap ne
  # peut pas garantir. Son invalidité est désormais portée NOMMÉMENT par
  # `cold_axis_valid` / `cold_axis_invalid_reason` et par `cold-axis.json` ;
  # COLD_AXIS_REQUIRED=1 restitue le comportement bloquant pour qui le veut.
  if [ "$COLD_AXIS_REQUIRED" = "1" ] && [ "$cold_axis_valid" != true ]; then
    measurement_valid=false
    measurement_invalid_reason="$cold_axis_reason"
  fi
  # Besoin C1 : un compteur d'activation ATTENDU mais absent est une invalidité
  # nommée, jamais un zéro silencieux.
  if [ "$C1_ACTIVATION_ENABLED" = true ] && [ "$SURCH_C1_EXPECT" = "require" ] \
     && [ "$C1_ACTIVATION_RUN_VALID" != true ]; then
    measurement_valid=false
    measurement_invalid_reason="\"${C1_ACTIVATION_RUN_REASON:-c1_activation_invalid}\""
  fi
  if [ "$source_fetch_profile_enabled" = true ] && [ "$source_fetch_profile_valid" != true ]; then
    measurement_valid=false
    measurement_invalid_reason="\"${source_fetch_profile_reason:-source_fetch_profile_invalid}\""
  fi
  # Besoin 4 : une ventilation disque muette ou qui ne boucle pas rend la
  # comparaison par composant fausse. INVALIDE, pas « 0 Mio gagnés ».
  if [ "$ENGINE" = "surch" ] && [ "$disk_ventilation_valid" != true ]; then
    measurement_valid=false
    measurement_invalid_reason="${disk_ventilation_reason:-\"disk_ventilation_invalid\"}"
  fi
  # Besoin 1 : une ventilation par forme incomplète ramène le lecteur à
  # l'agrégat 50/50, c'est-à-dire à un ratio ininterprétable.
  if [ "$PROBE_FORM_STATS_RUN_VALID" != true ]; then
    measurement_valid=false
    measurement_invalid_reason="\"${PROBE_FORM_STATS_RUN_REASON:-probe_form_stats_invalid}\""
  fi
  # Besoin 2 : le filet de sécurité de dernier recours. Les phases ont déjà
  # échoué en dur ci-dessus ; ce test garantit qu'aucun chemin ne peut publier
  # une mesure valide avec une preuve C2 rouge.
  if [ "$C2_STREAM_RUN_VALID" != true ]; then
    measurement_valid=false
    measurement_invalid_reason="\"${C2_STREAM_RUN_REASON:-c2_stream_invalid}\""
  fi
  local p2_json=""
  if [ "$P2_MEASURE" = "1" ]; then
    local p2_phase_records
    local p2_causal_phase_records
    local p2_expected_phase_records
    local p2_telemetry_records
    local p2_expected_telemetry_records
    local p2_image_id
    local p2_image_digest
    local p2_bulk_sha256
    local p2_mapping_sha256
    local p2_cpu_steal_percent
    p2_phase_records=$(wc -l < "$P2_PHASE_STATUS" 2>/dev/null); p2_phase_records=${p2_phase_records:-0}
    p2_causal_phase_records=$(jq -se '[.[] | select(.phase == "warm_match" or .phase == "match_control" or .phase == "warm_bool" or .phase == "bool_size10" or .phase == "bool_size0")] | length' "$P2_PHASE_STATUS" 2>/dev/null || printf '0')
    p2_cpu_steal_percent=$(jq -ser '[.[] | select(.phase == "warm_match" or .phase == "match_control" or .phase == "warm_bool" or .phase == "bool_size10" or .phase == "bool_size0") | .cpu_steal_percent | numbers] | if length == 5 then max else null end' "$P2_PHASE_STATUS" 2>/dev/null || printf 'null')
    p2_expected_phase_records=6
    p2_expected_telemetry_records=13
    if [ "$P2_REPLAY_MIX_5050" = "1" ]; then
      p2_expected_phase_records=7
      p2_expected_telemetry_records=15
    fi
    p2_telemetry_records=$(wc -l < "$P2_TELEMETRY_JSONL" 2>/dev/null); p2_telemetry_records=${p2_telemetry_records:-0}
    # Les cinq phases causales portent la preuve. MARTIN est une sonde
    # secondaire mesurée à part ; cold dépend des droits de reclaim et reste
    # diagnostique, sans pouvoir sauver ni invalider les phases causales.
    if ! jq -se '
      ([.[] | select(.phase == "warm_match" or .phase == "match_control" or .phase == "warm_bool" or .phase == "bool_size10" or .phase == "bool_size0")]) as $causal
      | ($causal | length == 5)
      and ([ $causal[] | .phase ] | sort == ["bool_size0", "bool_size10", "match_control", "warm_bool", "warm_match"])
      and all($causal[]; .valid == true and .cpu_steal_within_limit == true and .request_cache == false and .hits_total_positive == true)
      and ([.[] | select(.phase == "fixed_martin")] | length == 1)
      and ([.[] | select(.phase == "fixed_martin")] | all(.[]; .valid == true and .cpu_steal_within_limit == true))
    ' "$P2_PHASE_STATUS" 2>/dev/null | grep -qx true; then
      measurement_valid=false
      measurement_invalid_reason="\"p2_required_causal_phase_invalid_${p2_causal_phase_records}_of_5\""
    elif [ "$p2_phase_records" -ne "$p2_expected_phase_records" ]; then
      measurement_valid=false
      measurement_invalid_reason="\"p2_phase_records_${p2_phase_records}_of_${p2_expected_phase_records}\""
    elif [ "$p2_telemetry_records" -ne "$p2_expected_telemetry_records" ] \
      || ! jq -se '
        ([.[] | select(.phase == "index_ready" and .boundary == "snapshot")]) as $ready
        | ([.[] | select(.phase == "warm_match" or .phase == "match_control" or .phase == "warm_bool" or .phase == "bool_size10" or .phase == "bool_size0" or .phase == "fixed_martin")]) as $phases
        | ($ready | length == 1)
        and ($phases | length == 12)
        and ([ $phases[] | .phase + ":" + .boundary ] | sort == ["bool_size0:after", "bool_size0:before", "bool_size10:after", "bool_size10:before", "fixed_martin:after", "fixed_martin:before", "match_control:after", "match_control:before", "warm_bool:after", "warm_bool:before", "warm_match:after", "warm_match:before"])
      ' "$P2_TELEMETRY_JSONL" 2>/dev/null | grep -qx true; then
      measurement_valid=false
      measurement_invalid_reason="\"p2_telemetry_incomplete_${p2_telemetry_records}_of_${p2_expected_telemetry_records}\""
    fi
    p2_image_id=$(docker image inspect -f '{{.Id}}' "$SURCH_IMAGE" 2>/dev/null || true)
    p2_image_digest=$(docker image inspect -f '{{index .RepoDigests 0}}' "$SURCH_IMAGE" 2>/dev/null || true)
    [ -n "$p2_image_id" ] || p2_image_id="null"
    [ -n "$p2_image_digest" ] || p2_image_digest="$p2_image_id"
    p2_bulk_sha256=$(p2_manifest_value bulk_sha256 "$PROBE_MANIFEST")
    p2_mapping_sha256=$(p2_manifest_value mapping_sha256 "$PROBE_MANIFEST")
    p2_json=",\"p2\":{\"protocol\":\"$P2_PROTOCOL_VERSION\",\"variant\":\"$P2_VARIANT\",\"execution_id\":\"$P2_EXECUTION_ID\",\"input_manifest\":\"$PROBE_MANIFEST\",\"input_manifest_sha256\":\"$P2_INPUT_MANIFEST_SHA256\",\"bulk_sha256\":\"$p2_bulk_sha256\",\"mapping_sha256\":\"$p2_mapping_sha256\",\"phase_status_jsonl\":\"$P2_PHASE_STATUS\",\"stats_jsonl\":\"$P2_STATS_JSONL\",\"telemetry_jsonl\":\"$P2_TELEMETRY_JSONL\",\"image\":\"$SURCH_IMAGE\",\"image_id\":\"$p2_image_id\",\"image_digest\":\"$p2_image_digest\",\"observed_cpu_configuration\":{\"nproc\":$HOST_CPU_COUNT,\"engine_cpuset\":\"$CPUSET\",\"probe_cpuset\":\"$PROBE_CPUSET\"},\"cpu_steal_percent\":$p2_cpu_steal_percent,\"cpu_steal_limit_percent\":$P2_CPU_STEAL_MAX_PERCENT,\"cpu_steal_scope\":\"max_causal_phase\",\"c2_stream_expect\":\"$SURCH_C2_STREAM_EXPECT\",\"c2_stream_metric\":\"$SURCH_C2_STREAM_METRIC\",\"source_compress_mode\":\"$SURCH_SOURCE_COMPRESS_MODE\",\"source_write_mode\":\"$SURCH_SOURCE_WRITE_MODE\",\"required_causal_phase_records\":5,\"causal_phase_records\":$p2_causal_phase_records,\"secondary_fixed_phase_records\":1,\"expected_phase_records\":$p2_expected_phase_records,\"expected_telemetry_records\":$p2_expected_telemetry_records,\"telemetry_records\":$p2_telemetry_records,\"replay_mix_5050\":$P2_REPLAY_MIX_5050,\"cold_phase_optional\":true,\"blocks_ratio_target\":0.25,\"segment_gate\":\"$P2_SEGMENT_GATE\",\"required_segments\":$P2_REQUIRED_SEGMENTS,\"expected_docs\":$P2_EXPECTED_DOCS,\"phase_records\":$p2_phase_records}"
  fi
  local source_fetch_profile_reason_json="null"
  local source_fetch_random_gate_json="null"
  [ -n "$source_fetch_profile_reason" ] && source_fetch_profile_reason_json="\"$source_fetch_profile_reason\""
  [ "$source_fetch_random_hydrated_8plus_gate" != "null" ] && source_fetch_random_gate_json="\"$source_fetch_random_hydrated_8plus_gate\""
  local source_fetch_before_json="null"
  local source_fetch_fixed_json="null"
  local source_fetch_random_json="null"
  local source_fetch_no_source_json="null"
  local source_fetch_cold_json="null"
  local source_fetch_fixed_delta_json="null"
  local source_fetch_random_delta_json="null"
  local source_fetch_no_source_delta_json="null"
  local source_fetch_cold_delta_json="null"
  local source_fetch_fixed_jsonl_json="null"
  local source_fetch_random_jsonl_json="null"
  local source_fetch_no_source_jsonl_json="null"
  local source_fetch_cold_jsonl_json="null"
  [ "$source_fetch_before_fixed" = "null" ] || source_fetch_before_json="\"$source_fetch_before_fixed\""
  [ "$source_fetch_after_fixed" = "null" ] || source_fetch_fixed_json="\"$source_fetch_after_fixed\""
  [ "$source_fetch_after_random" = "null" ] || source_fetch_random_json="\"$source_fetch_after_random\""
  [ "$source_fetch_after_no_source" = "null" ] || source_fetch_no_source_json="\"$source_fetch_after_no_source\""
  [ "$source_fetch_after_cold" = "null" ] || source_fetch_cold_json="\"$source_fetch_after_cold\""
  [ "$source_fetch_fixed_delta" = "null" ] || source_fetch_fixed_delta_json="\"$source_fetch_fixed_delta\""
  [ "$source_fetch_random_delta" = "null" ] || source_fetch_random_delta_json="\"$source_fetch_random_delta\""
  [ "$source_fetch_no_source_delta" = "null" ] || source_fetch_no_source_delta_json="\"$source_fetch_no_source_delta\""
  [ "$source_fetch_cold_delta" = "null" ] || source_fetch_cold_delta_json="\"$source_fetch_cold_delta\""
  [ "$source_fetch_fixed_jsonl" = "null" ] || source_fetch_fixed_jsonl_json="\"$source_fetch_fixed_jsonl\""
  [ "$source_fetch_random_jsonl" = "null" ] || source_fetch_random_jsonl_json="\"$source_fetch_random_jsonl\""
  [ "$source_fetch_no_source_jsonl" = "null" ] || source_fetch_no_source_jsonl_json="\"$source_fetch_no_source_jsonl\""
  [ "$source_fetch_cold_jsonl" = "null" ] || source_fetch_cold_jsonl_json="\"$source_fetch_cold_jsonl\""
  local source_fetch_prometheus_json="$source_fetch_no_source_json"
  [ "$cold_ok" = true ] && source_fetch_prometheus_json="$source_fetch_cold_json"
  local source_fetch_metrics_json="$source_fetch_prometheus_json,\"measurement_valid\":$measurement_valid,\"measurement_invalid_reason\":$measurement_invalid_reason,\"source_fetch_profile_valid\":$source_fetch_profile_valid,\"source_fetch_profile_invalid_reason\":$source_fetch_profile_reason_json,\"source_fetch_random_worker_participations\":$source_fetch_random_worker_participations,\"source_fetch_random_hydrated_8plus_requests\":$source_fetch_random_hydrated_8plus_requests,\"source_fetch_random_hydrated_8plus_gate\":$source_fetch_random_gate_json,\"source_fetch_jsonl\":{\"fixed\":$source_fetch_fixed_jsonl_json,\"random\":$source_fetch_random_jsonl_json,\"no_source\":$source_fetch_no_source_jsonl_json,\"cold\":$source_fetch_cold_jsonl_json},\"source_fetch_snapshots\":{\"before_fixed\":$source_fetch_before_json,\"after_fixed\":$source_fetch_fixed_json,\"after_random\":$source_fetch_random_json,\"after_no_source\":$source_fetch_no_source_json,\"after_cold\":$source_fetch_cold_json},\"source_fetch_deltas\":{\"fixed\":$source_fetch_fixed_delta_json,\"random\":$source_fetch_random_delta_json,\"no_source\":$source_fetch_no_source_delta_json,\"cold\":$source_fetch_cold_delta_json}"

  echo "{\"engine\":\"$ENGINE\",\"mem_limit\":\"$MEM_LIMIT\",\"cpuset\":\"$CPUSET\",\"probe_cpuset\":\"$PROBE_CPUSET\",\"probe_cpu_count\":$HOST_CPU_COUNT,\"probe_connection_reuse\":{\"fixed\":\"single_curl_next\",\"random\":\"single_curl_next\",\"no_source\":\"single_curl_next\",\"cold\":\"one_curl_per_reclaim\"},\"survived_boot\":true,\"survived_index\":true,\"count\":$cnt,\"expected\":$NDOCS,\"indexed\":$indexed,\"item_errors\":$item_err,\"index_doc_s\":$dps,\"rss_container\":\"$rss\",\"disk_mib\":\"$disk\",\"lat_p50_ms\":$lat50,\"lat_p95_ms\":$lat95,\"lat_p99_ms\":$lat99,\"lat_fixed_raw_s_file\":\"$fixed_raw\",\"lat_fixed_client_s_file\":\"$fixed_raw\",\"lat_fixed_took_ms_file\":\"$fixed_took_raw\",\"lat_fixed_probe_overhead_ms_file\":\"$fixed_overhead_raw\",\"lat_fixed_client_p50_ms\":$lat50,\"lat_fixed_client_p95_ms\":$lat95,\"lat_fixed_client_p99_ms\":$lat99,\"lat_fixed_took_p50_ms\":$lat_fixed_took50,\"lat_fixed_took_p95_ms\":$lat_fixed_took95,\"lat_fixed_took_p99_ms\":$lat_fixed_took99,\"lat_fixed_probe_overhead_p50_ms\":$lat_fixed_probe50,\"lat_fixed_probe_overhead_p95_ms\":$lat_fixed_probe95,\"lat_fixed_probe_overhead_p99_ms\":$lat_fixed_probe99,\"lat_rand_p50_ms\":$latr50,\"lat_rand_p95_ms\":$latr95,\"lat_rand_p99_ms\":$latr99,\"lat_rand_raw_s_file\":\"$random_raw\",\"lat_rand_client_s_file\":\"$random_raw\",\"lat_rand_took_ms_file\":\"$random_took_raw\",\"lat_rand_probe_overhead_ms_file\":\"$random_overhead_raw\",\"lat_rand_client_p50_ms\":$latr50,\"lat_rand_client_p95_ms\":$latr95,\"lat_rand_client_p99_ms\":$latr99,\"lat_rand_took_p50_ms\":$lat_rand_took50,\"lat_rand_took_p95_ms\":$lat_rand_took95,\"lat_rand_took_p99_ms\":$lat_rand_took99,\"lat_rand_probe_overhead_p50_ms\":$lat_rand_probe50,\"lat_rand_probe_overhead_p95_ms\":$lat_rand_probe95,\"lat_rand_probe_overhead_p99_ms\":$lat_rand_probe99,\"lat_no_source_p50_ms\":$latn50,\"lat_no_source_p95_ms\":$latn95,\"lat_no_source_p99_ms\":$latn99,\"lat_no_source_raw_s_file\":\"$no_source_raw\",\"lat_no_source_client_s_file\":\"$no_source_raw\",\"lat_no_source_took_ms_file\":\"$no_source_took_raw\",\"lat_no_source_probe_overhead_ms_file\":\"$no_source_overhead_raw\",\"lat_no_source_client_p50_ms\":$latn50,\"lat_no_source_client_p95_ms\":$latn95,\"lat_no_source_client_p99_ms\":$latn99,\"lat_no_source_took_p50_ms\":$lat_no_source_took50,\"lat_no_source_took_p95_ms\":$lat_no_source_took95,\"lat_no_source_took_p99_ms\":$lat_no_source_took99,\"lat_no_source_probe_overhead_p50_ms\":$lat_no_source_probe50,\"lat_no_source_probe_overhead_p95_ms\":$lat_no_source_probe95,\"lat_no_source_probe_overhead_p99_ms\":$lat_no_source_probe99,\"cold_probe_attempted\":$cold_attempted,\"cold_probe_ok\":$cold_ok,\"cold_probe_requests\":$COLD_PROBE_REQUESTS,\"cold_reclaimed_requests\":$cold_reclaimed_requests,\"cold_reclaim_audit_tsv\":\"$cold_reclaim_audit\",\"cold_reclaim_audit_records\":$cold_reclaim_audit_records,\"cold_skip_reason\":$cold_skip_json,\"cold_method\":$cold_method_json,\"cold_axis_valid\":$cold_axis_valid,\"cold_axis_invalid_reason\":$cold_axis_reason,\"cold_axis_required\":$COLD_AXIS_REQUIRED,\"cold_reclaim_request_percent\":$COLD_RECLAIM_REQUEST_PERCENT,\"cold_reclaim_min_evicted_percent\":$COLD_RECLAIM_MIN_EVICTED_PERCENT,\"cold_reclaim_evicted_percent_min\":$COLD_AUDIT_EVICTED_MIN_PERCENT,\"cold_reclaim_evicted_percent_p50\":$COLD_AUDIT_EVICTED_P50_PERCENT,\"cold_reclaim_evicted_percent_max\":$COLD_AUDIT_EVICTED_MAX_PERCENT,\"cold_reclaim_attempts_below_floor\":$COLD_AUDIT_BELOW_FLOOR,\"cold_reclaim_audit_columns\":\"request_no,file_before,file_after,file_after_max,memory_current,reclaim_target,write_rc,evicted_bytes,evicted_percent,min_evicted_percent,verdict\",\"lat_cold_p50_ms\":$latc50,\"lat_cold_p95_ms\":$latc95,\"lat_cold_p99_ms\":$latc99,\"lat_cold_raw_s_file\":\"$cold_raw\",\"lat_cold_client_s_file\":\"$cold_raw\",\"lat_cold_took_ms_file\":\"$cold_took_raw\",\"lat_cold_probe_overhead_ms_file\":\"$cold_overhead_raw\",\"lat_cold_client_p50_ms\":$latc50,\"lat_cold_client_p95_ms\":$latc95,\"lat_cold_client_p99_ms\":$latc99,\"lat_cold_took_p50_ms\":$lat_cold_took50,\"lat_cold_took_p95_ms\":$lat_cold_took95,\"lat_cold_took_p99_ms\":$lat_cold_took99,\"lat_cold_probe_overhead_p50_ms\":$lat_cold_probe50,\"lat_cold_probe_overhead_p95_ms\":$lat_cold_probe95,\"lat_cold_probe_overhead_p99_ms\":$lat_cold_probe99,\"mem_anon_bytes_warm\":$mem_anon_warm,\"mem_file_bytes_warm\":$mem_file_warm,\"mem_anon_bytes_cold\":$mem_anon_cold,\"mem_file_bytes_cold\":$mem_file_cold,\"source_compress\":\"${SURCH_SOURCE_COMPRESS:-0}\",\"source_compress_mode\":$source_compress_mode_json,\"source_write_mode\":\"$SURCH_SOURCE_WRITE_MODE\",\"disk_bytes_postings\":$disk_bytes_postings,\"disk_bytes_subfields\":$disk_bytes_subfields,\"disk_bytes_source\":$disk_bytes_source,\"disk_bytes_fst_merge\":$disk_bytes_fst_merge,\"disk_bytes_other\":$disk_bytes_other,\"disk_bytes_total\":$disk_bytes_total,\"disk_files_total\":$disk_files_total,\"disk_ventilation_valid\":$disk_ventilation_valid,\"disk_ventilation_reason\":$disk_ventilation_reason,\"files_postings_count\":$files_postings_count,\"segment_count\":$segment_count,\"lat_rand_form_mix_not_conclusive\":true,\"lat_by_form_jsonl\":\"$PROBE_BY_FORM_JSONL\",\"lat_by_form_valid\":$PROBE_FORM_STATS_RUN_VALID,\"c2_stream_expect\":\"$SURCH_C2_STREAM_EXPECT\",\"c2_stream_metric\":\"$SURCH_C2_STREAM_METRIC\",\"c2_stream_checked\":$C2_STREAM_ENABLED,\"c2_stream_jsonl\":\"$C2_STREAM_JSONL\",\"c2_stream_valid\":$C2_STREAM_RUN_VALID,\"c1_expect\":\"$SURCH_C1_EXPECT\",\"c1_activation_checked\":$C1_ACTIVATION_ENABLED,\"c1_activation_valid\":$C1_ACTIVATION_RUN_VALID,\"c1_activation_invalid_reason\":$( [ -n "$C1_ACTIVATION_RUN_REASON" ] && printf '"%s"' "$C1_ACTIVATION_RUN_REASON" || printf 'null' ),\"c1_activation_jsonl\":\"$C1_ACTIVATION_JSONL\",\"c1_metrics_required\":\"$SURCH_C1_METRICS_REQUIRED\",\"c1_metrics_optional\":\"$SURCH_C1_METRICS_OPTIONAL\",\"source_fetch_profile_enabled\":$source_fetch_profile_enabled,\"source_fetch_prometheus_file\":$source_fetch_metrics_json$p2_json}" > "$OUT_DIR/$ENGINE.json"
  log "$ENGINE : mesure valide=$measurement_valid | ${dps} doc/s | RSS $rss | disk ${disk}MiB | fixe client ${lat50}/${lat95}/${lat99}, moteur ${lat_fixed_took50}/${lat_fixed_took95}/${lat_fixed_took99}, sonde ${lat_fixed_probe50}/${lat_fixed_probe95}/${lat_fixed_probe99} | rand client ${latr50}/${latr95}/${latr99}, moteur ${lat_rand_took50}/${lat_rand_took95}/${lat_rand_took99}, sonde ${lat_rand_probe50}/${lat_rand_probe95}/${lat_rand_probe99} | témoin client ${latn50}/${latn95}/${latn99}, moteur ${lat_no_source_took50}/${lat_no_source_took95}/${lat_no_source_took99}, sonde ${lat_no_source_probe50}/${lat_no_source_probe95}/${lat_no_source_probe99} | cold client ${latc50}/${latc95}/${latc99}, moteur ${lat_cold_took50}/${lat_cold_took95}/${lat_cold_took99}, sonde ${lat_cold_probe50}/${lat_cold_probe95}/${lat_cold_probe99} (reclaims=$cold_reclaimed_requests/$COLD_PROBE_REQUESTS audit=$cold_reclaim_audit_records/$COLD_PROBE_REQUESTS ok=$cold_ok axe_froid=$cold_axis_valid éviction min/p50/max=${COLD_AUDIT_EVICTED_MIN_PERCENT}/${COLD_AUDIT_EVICTED_P50_PERCENT}/${COLD_AUDIT_EVICTED_MAX_PERCENT}% seuil=${COLD_RECLAIM_MIN_EVICTED_PERCENT}% skip=${cold_skip_reason:-none}) ms"
  [ "$HOLD_SECONDS" -gt 0 ] 2>/dev/null && { log "$ENGINE : HOLD_SECONDS=$HOLD_SECONDS avant teardown (brancher artillery-replay.sh sur $NET / $CID)"; sleep "$HOLD_SECONDS"; }
  docker rm -f "$CID" >/dev/null 2>&1; docker volume rm "fairab-vol-$ENGINE" >/dev/null 2>&1
  [ "$measurement_valid" = true ]
}

ENGINES="${ENGINES:-es surch}"   # ex: ENGINES=surch pour rejouer un seul moteur
run_failed=0
for _e in $ENGINES; do run_engine "$_e" || run_failed=1; done

# ---- SYMÉTRIE de l'axe froid entre moteurs ----
# La comparaison n'a de sens que si les DEUX moteurs ont subi le même traitement
# froid. Un moteur qui obtient sa série et l'autre non ne produit pas une
# comparaison dégradée : il produit une invalidité NOMMÉE, écrite dans
# `cold-axis.json`, et la phase froide est écartée des ratios.
if [ "$P2_MEASURE" != "1" ] && [ -s "$OUT_DIR/es.json" ] && [ -s "$OUT_DIR/surch.json" ]; then
  cold_axis_symmetry "$OUT_DIR/es.json" "$OUT_DIR/surch.json" "$OUT_DIR/cold-axis.json" || true
  case "$COLD_SYMMETRY_STATUS" in
    symmetric_valid)
      log "axe froid : les deux moteurs ont obtenu leur série froide complète au seuil pré-engagé ${COLD_RECLAIM_MIN_EVICTED_PERCENT} % d'éviction du cache de pages ($OUT_DIR/cold-axis.json)" ;;
    *)
      err "AXE FROID INVALIDE : $COLD_SYMMETRY_REASON (voir $OUT_DIR/cold-axis.json). Les axes latence chaude, indexation (doc/s) et disque restent jugés sur leurs propres preuves."
      if [ "$COLD_AXIS_REQUIRED" = "1" ]; then run_failed=1; fi ;;
  esac
fi

# Ratios surch/ES PAR FORME dès que les deux moteurs ont tourné dans ce
# OUT_DIR. Le fichier ne contient AUCUN agrégat : c'est la seule table de
# ratios sur laquelle une conclusion latence est légitime.
if [ "$P2_MEASURE" != "1" ] && [ -s "$OUT_DIR/es.by-form.jsonl" ] && [ -s "$OUT_DIR/surch.by-form.jsonl" ]; then
  if by_form_ratios_publish "$OUT_DIR/es.by-form.jsonl" "$OUT_DIR/surch.by-form.jsonl" \
       "$OUT_DIR/by-form-ratios.jsonl" "$OUT_DIR/by-form-ratios.status.json"; then
    log "ratios par forme ($BY_FORM_PUBLISH_SCOPE) : $OUT_DIR/by-form-ratios.jsonl — état : $OUT_DIR/by-form-ratios.status.json (aucun agrégat — un ratio toutes formes confondues est ininterprétable)"
  else
    err "ratios par forme impossibles : $BY_FORM_PUBLISH_REASON — état : $OUT_DIR/by-form-ratios.status.json"
    run_failed=1
  fi
fi

log "=== SCORECARD ($MEM_LIMIT, $NDOCS docs, cpuset $CPUSET) ==="
for e in es surch; do cat "$OUT_DIR/$e.json" 2>/dev/null; echo; done
docker network rm "$NET" >/dev/null 2>&1 || true
exit "$run_failed"
