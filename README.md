# <img src="icon.png" width="36" align="top"> QuickFind

**Find any file or folder on your Windows PC as fast as you can type.**

Type part of a name and the results appear straight away. Then open the file, or show it in its folder. That's it.

![QuickFind showing search results](screenshot.png)

## How fast is it?

Measured on an everyday 8-core Windows 11 PC with 1.49 million files and folders:

| | Time |
| --- | --- |
| Open and ready to search | **Under 1 second** |
| Typical search | **Under 0.05 seconds** |
| New files show up in results | **About 1 second** |

## Install

### [⬇ Download QuickFind for Windows](https://github.com/squaggler/quickfind/releases/latest/download/QuickFind-Setup.exe)

1. Click the link above, then open the file you downloaded.
2. If Windows shows a blue **"Windows protected your PC"** box, click **More info**, then **Run anyway**. Windows shows this for small apps that have not paid for a signing certificate.
3. Click **Next**, then **Install**.

QuickFind is now in your Start menu. You do not need an administrator password.

<details>
<summary><b>Prefer to install with a command?</b></summary>

1. Press the **Start** button, type **PowerShell** and press **Enter**.
2. Copy this line, paste it into the window (right-click pastes) and press **Enter**:

```powershell
curl.exe -L -o "$env:TEMP\QuickFind-Setup.exe" https://github.com/squaggler/quickfind/releases/latest/download/QuickFind-Setup.exe; & "$env:TEMP\QuickFind-Setup.exe"
```

3. Follow the installer as normal.

</details>

## How to use it

The first time you open QuickFind it takes a minute or so to learn what is on your PC. After that it is ready almost instantly.

| To do this | Do this |
| --- | --- |
| Find something | Type part of its name, such as `holiday` |
| Find a type of file | Type its ending, such as `.pdf` |
| Narrow it down | Type more words, such as `holiday 2025 .jpg` |
| Open it | Double-click it, or press **Enter** |
| See it in its folder | Click **Show in folder**, or press **Ctrl + Enter** |
| Sort the list | Click a column heading. Click again to reverse, and a third time for best matches first |

## Good to know

- **It keeps itself up to date.** New, renamed and deleted files show up on their own.
- **It stays out of the way.** Closing the window leaves QuickFind running quietly by the clock, using next to no processor time. To close it fully, right-click its icon there and choose **Quit**.
- **It is private.** It looks at names, sizes and dates, never inside your files. Nothing leaves your PC.
- **It searches your PC's own drives**, not USB sticks or network drives.

## Remove it

Open **Settings > Apps > Installed apps**, find **QuickFind**, and choose **Uninstall**.

<details>
<summary><b>For developers</b></summary>

Written in Rust using the plain Windows interface. Run `cargo build --release` to build the app, then compile `installer.iss` with [Inno Setup](https://jrsoftware.org/isinfo.php) to build the installer.

</details>
