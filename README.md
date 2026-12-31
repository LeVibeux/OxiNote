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

## Contrôle de source (Git)

L'icône de branche de la barre latérale gauche ouvre le contrôle de source du vault :

- **Modifications** : fichiers changés depuis le dernier commit, en arbre (`U` nouveau,
  `M` modifié, `D` supprimé, `R` renommé). Un clic montre les différences.
- **À recevoir / À envoyer** : fichiers concernés par le prochain pull et le prochain push.
- **Commits** : graphe des branches. Un cercle vide marque un commit présent d'un seul côté
  (`↑` à envoyer, `↓` à recevoir) ; un clic liste ses fichiers.

*Synchroniser* enchaîne commit, pull et push. Le réseau n'est utilisé qu'à la demande, un push
n'est jamais forcé, et un pull qui créerait un conflit ou remplacerait un fichier ignoré ne
change rien. Tant qu'une fusion est inachevée, OxiNote ne fait aucun commit. L'authentification est celle de
Git sur la machine (clé SSH ou gestionnaire d'identifiants).

## Développement

```sh
cargo test --workspace
cargo run -p oxi-cli -- stats examples/sample-vault
cargo run -p oxi-app -- examples/sample-vault
```
