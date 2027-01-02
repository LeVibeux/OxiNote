<p align="center">
  <img src="assets/logo/oxinote-icon-256.png" alt="Logo OxiNote" width="160">
</p>

<h1 align="center">OxiNote</h1>

Application de notes Markdown écrite en Rust, compatible avec les vaults Obsidian existants.

Voir [PLAN.md](PLAN.md) pour l'architecture et la feuille de route.

## Installation

Téléchargez l'archive de votre système dans les
[Releases](https://github.com/LeVibeux/OxiNote/releases) (macOS Apple Silicon et
Intel, Windows, Linux). Elle contient l'application et le CLI `oxinote`.

Sur Ubuntu / Debian, installez le paquet `.deb` (double-clic, ou
`sudo apt install ./oxinote_<version>_amd64.deb`) : OxiNote apparaît dans le menu
des applications et `oxinote` est disponible dans le terminal.

### Réouverture du coffre

Sans argument, OxiNote rouvre le dernier coffre et restaure les onglets de
`.obsidian/workspace-oxinote.json`. Si aucune page ne peut être restaurée,
OxiNote cherche le document actif dans `.obsidian/workspace.json` sans modifier
ce fichier. Utilisez `oxinote-app --fresh` pour afficher le sélecteur de coffres.

Pendant l’indexation, vous pouvez lire et modifier les notes. Les recherches et
les liens entrants se complètent à la fin du chargement. Les renommages qui
réécrivent les liens doivent attendre la fin de l’indexation.

Le cache local contient le texte des notes en clair et leurs métadonnées.
Il se trouve hors du coffre dans le dossier de cache de l’application
(`$XDG_CACHE_HOME/oxinote/indexes` ou `~/.cache/oxinote/indexes` sous Linux).
Vous pouvez le supprimer après avoir fermé OxiNote. Il sera reconstruit à
la prochaine ouverture.

### Apparence

Dans *Settings → Appearance → Color scheme*, choisissez **System** pour suivre
les changements du bureau sans redémarrer, ou **Light** et **Dark** pour fixer
le thème. La palette de commandes propose aussi *Appearance: Follow system theme*.
OxiNote conserve le choix du coffre dans `.obsidian/appearance.json`. Sous Linux,
le suivi utilise le portail de préférences du bureau (XDG Desktop Portal).

### Mises à jour

OxiNote vérifie une fois par jour au démarrage si une nouvelle release est publiée,
la télécharge, vérifie sa somme SHA-256 et l'installe ; elle s'applique au prochain
redémarrage. *Réglages › About* permet de choisir « Installer automatiquement »
(par défaut), « Me prévenir seulement » ou « Désactivées », et de lancer une
vérification. Une installation par le paquet `.deb` (dans `/usr`) ou dans un dossier
non modifiable est seulement signalée : mettez-la à jour avec le nouveau paquet.

Pour publier une version : mettez d'abord à jour `version` dans `Cargo.toml`
(`[workspace.package]`), puis onglet *Actions* → *Release* → *Run workflow* avec la
même version (`v0.1.0`, ou `v0.1.0-rc.1` pour une pré-release), ou poussez un tag
`vX.Y.Z`. Le workflow `.github/workflows/release.yml` vérifie la version, compile et
publie la release.

## Développement

```sh
cargo test --workspace
cargo run -p oxi-cli -- stats examples/sample-vault
cargo run -p oxi-app -- examples/sample-vault
```
