// Aira per-user Windows installer (WinForms, .NET Framework 4.x).
// Compiled by build-installer.ps1; payload.zip and Uninstall.exe are embedded resources.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Globalization;
using System.IO;
using System.IO.Compression;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Threading;
using System.Windows.Forms;
using Microsoft.Win32;

namespace AiraSetup
{
    internal static class Program
    {
        internal static readonly bool Ru =
            CultureInfo.CurrentUICulture.Name.StartsWith("ru", StringComparison.OrdinalIgnoreCase);

        internal static string T(string ru, string en)
        {
            return Ru ? ru : en;
        }

        [STAThread]
        private static int Main(string[] args)
        {
            Options options = Options.Parse(args);
            if (options.Silent)
            {
                try
                {
                    InstallerEngine.Install(options);
                    return 0;
                }
                catch (Exception ex)
                {
                    try
                    {
                        File.WriteAllText(
                            Path.Combine(Path.GetTempPath(), "AiraSetup-error.log"),
                            DateTime.Now.ToString("s") + " " + ex);
                    }
                    catch { }
                    return 1;
                }
            }

            Application.EnableVisualStyles();
            Application.SetCompatibleTextRenderingDefault(false);
            using (SetupForm form = new SetupForm(options))
            {
                Application.Run(form);
                return form.ExitCode;
            }
        }
    }

    internal sealed class Options
    {
        public bool Silent;
        public string InstallDir;
        public bool DesktopShortcut = true;
        public bool StartMenuShortcut = true;
        public bool Launch = true;

        public static Options Parse(string[] args)
        {
            Options o = new Options();
            if (args != null)
            {
                foreach (string raw in args)
                {
                    string a = raw.Trim();
                    if (a.Equals("/silent", StringComparison.OrdinalIgnoreCase) ||
                        a.Equals("--silent", StringComparison.OrdinalIgnoreCase) ||
                        a.Equals("/s", StringComparison.OrdinalIgnoreCase))
                        o.Silent = true;
                    else if (a.Equals("/nodesktop", StringComparison.OrdinalIgnoreCase) ||
                             a.Equals("--no-desktop", StringComparison.OrdinalIgnoreCase))
                        o.DesktopShortcut = false;
                    else if (a.Equals("/nostartmenu", StringComparison.OrdinalIgnoreCase) ||
                             a.Equals("--no-start-menu", StringComparison.OrdinalIgnoreCase))
                        o.StartMenuShortcut = false;
                    else if (a.Equals("/nolaunch", StringComparison.OrdinalIgnoreCase) ||
                             a.Equals("--no-launch", StringComparison.OrdinalIgnoreCase))
                        o.Launch = false;
                    else if (a.StartsWith("/dir=", StringComparison.OrdinalIgnoreCase))
                        o.InstallDir = a.Substring(5).Trim().Trim('"');
                    else if (a.StartsWith("--dir=", StringComparison.OrdinalIgnoreCase))
                        o.InstallDir = a.Substring(6).Trim().Trim('"');
                }
            }
            return o;
        }
    }

    internal static class InstallerEngine
    {
        private const string UninstallKey = @"Software\Microsoft\Windows\CurrentVersion\Uninstall\Aira";

        public static string ExistingInstallDir()
        {
            try
            {
                using (RegistryKey key = Registry.CurrentUser.OpenSubKey(UninstallKey, false))
                {
                    if (key != null)
                    {
                        string dir = key.GetValue("InstallLocation") as string;
                        if (!string.IsNullOrWhiteSpace(dir)) return dir.Trim();
                    }
                }
            }
            catch { }
            return null;
        }

        public static string DefaultInstallDir()
        {
            string existing = ExistingInstallDir();
            if (!string.IsNullOrWhiteSpace(existing)) return existing;
            return Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                "Programs",
                "Aira");
        }

        public static void Install(Options o)
        {
            string dir = (o.InstallDir ?? "").Trim();
            if (dir.Length == 0) dir = DefaultInstallDir();
            dir = Path.GetFullPath(Environment.ExpandEnvironmentVariables(dir));
            string root = Path.GetPathRoot(dir);
            if (string.Equals(dir.TrimEnd('\\'), root.TrimEnd('\\'), StringComparison.OrdinalIgnoreCase))
                throw new Exception(Program.T(
                    "Нельзя установить Aira в корень диска. Выберите папку.",
                    "Aira cannot be installed into a drive root. Choose a folder."));

            Install(o, dir, null);
        }

        public static void Install(Options o, string dir, Action<int, string> report)
        {
            if (report == null) report = delegate { };

            report(2, Program.T("Подготовка папки установки...", "Preparing install folder..."));
            try
            {
                Directory.CreateDirectory(dir);
                string probe = Path.Combine(dir, ".aira-write-test-" + Guid.NewGuid().ToString("N"));
                File.WriteAllText(probe, "ok");
                File.Delete(probe);
            }
            catch (UnauthorizedAccessException)
            {
                throw new Exception(Program.T(
                    "Нет прав на запись в выбранную папку.\nВыберите папку в профиле пользователя, например:\n" +
                    Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Programs", "Aira"),
                    "No permission to write to the selected folder.\nChoose a folder inside your user profile, for example:\n" +
                    Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Programs", "Aira")));
            }
            catch (IOException ex)
            {
                throw new Exception(Program.T("Не удалось подготовить папку установки: ", "Could not prepare the install folder: ") + ex.Message);
            }

            report(5, Program.T("Закрытие запущенной Aira...", "Closing running Aira..."));
            StopRunningApp();

            report(8, Program.T("Распаковка файлов...", "Extracting files..."));
            ExtractPayload(dir, delegate(int percent, long done, long total)
            {
                int pct = 8 + (int)(percent * 0.74);
                report(pct, Program.T("Распаковка файлов... ", "Extracting files... ") +
                    FormatMb(done) + " / " + FormatMb(total));
            });

            report(84, Program.T("Завершение установки...", "Finalizing install..."));
            string exePath = Path.Combine(dir, "aira-desktop.exe");
            string iconPath = Path.Combine(dir, "aira.ico");
            if (!File.Exists(iconPath)) iconPath = exePath;

            // Extract the uninstaller from the embedded resource.
            string uninstallerPath = Path.Combine(dir, "Uninstall.exe");
            using (Stream s = OpenResource("Uninstall.exe"))
            using (FileStream fs = new FileStream(uninstallerPath, FileMode.Create, FileAccess.Write, FileShare.None))
            {
                s.CopyTo(fs);
            }

            report(88, Program.T("Создание ярлыков...", "Creating shortcuts..."));
            string programs = Environment.GetFolderPath(Environment.SpecialFolder.Programs);
            string startMenuDir = Path.Combine(programs, "Aira");
            string startMenuLnk = Path.Combine(startMenuDir, "Aira.lnk");
            string desktopLnk = Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.DesktopDirectory), "Aira.lnk");

            if (o.StartMenuShortcut)
            {
                Directory.CreateDirectory(startMenuDir);
                CreateShortcut(startMenuLnk, exePath, dir, "Aira", iconPath);
            }
            else
            {
                TryDeleteFile(startMenuLnk);
                TryDeleteEmptyDir(startMenuDir);
            }

            if (o.DesktopShortcut)
            {
                CreateShortcut(desktopLnk, exePath, dir, "Aira", iconPath);
            }
            else
            {
                TryDeleteFile(desktopLnk);
            }
            // Ask Explorer to refresh shortcut/icon caches so the new Aira icon shows immediately.
            try { SHChangeNotify(0x08000000, 0, IntPtr.Zero, IntPtr.Zero); } catch { }

            report(94, Program.T("Регистрация в системе...", "Registering in Windows..."));
            long installedBytes = 0;
            try
            {
                foreach (string f in Directory.GetFiles(dir, "*", SearchOption.AllDirectories))
                {
                    try { installedBytes += new FileInfo(f).Length; } catch { }
                }
            }
            catch { }
            WriteUninstallEntry(dir, exePath, installedBytes, iconPath);

            report(100, Program.T("Готово", "Done"));

            if (o.Launch)
            {
                try
                {
                    ProcessStartInfo psi = new ProcessStartInfo(exePath);
                    psi.WorkingDirectory = dir;
                    psi.UseShellExecute = true;
                    Process.Start(psi);
                }
                catch { }
            }
        }

        private static void StopRunningApp()
        {
            Process[] procs = Process.GetProcessesByName("aira-desktop");
            foreach (Process p in procs)
            {
                try
                {
                    if (!p.HasExited)
                    {
                        p.Kill();
                        p.WaitForExit(5000);
                    }
                }
                catch { }
                try { p.Dispose(); } catch { }
            }
            if (procs.Length > 0) Thread.Sleep(300);
        }

        private static Stream OpenResource(string name)
        {
            Stream s = Assembly.GetExecutingAssembly().GetManifestResourceStream(name);
            if (s == null)
                throw new InvalidOperationException("Embedded installer resource is missing: " + name);
            return s;
        }

        private static void ExtractPayload(string dir, Action<int, long, long> progress)
        {
            string dirFull = Path.GetFullPath(dir);
            if (!dirFull.EndsWith(Path.DirectorySeparatorChar.ToString()))
                dirFull += Path.DirectorySeparatorChar;

            using (Stream stream = OpenResource("payload.zip"))
            using (ZipArchive zip = new ZipArchive(stream, ZipArchiveMode.Read))
            {
                long total = 0;
                foreach (ZipArchiveEntry e in zip.Entries)
                {
                    if (!string.IsNullOrEmpty(e.Name)) total += e.Length;
                }
                if (total <= 0) total = 1;

                long done = 0;
                int lastPercent = -1;
                byte[] buffer = new byte[512 * 1024];
                foreach (ZipArchiveEntry e in zip.Entries)
                {
                    if (string.IsNullOrEmpty(e.Name)) continue;
                    string rel = e.FullName.Replace('/', Path.DirectorySeparatorChar);
                    string dest = Path.GetFullPath(Path.Combine(dirFull, rel));
                    if (!dest.StartsWith(dirFull, StringComparison.OrdinalIgnoreCase))
                        throw new InvalidOperationException("Unexpected payload path: " + e.FullName);

                    string parent = Path.GetDirectoryName(dest);
                    if (!string.IsNullOrEmpty(parent)) Directory.CreateDirectory(parent);

                    using (Stream input = e.Open())
                    using (FileStream output = OpenWithRetry(dest))
                    {
                        int read;
                        while ((read = input.Read(buffer, 0, buffer.Length)) > 0)
                        {
                            output.Write(buffer, 0, read);
                            done += read;
                            int pct = (int)(done * 100 / total);
                            if (pct != lastPercent && pct > lastPercent)
                            {
                                lastPercent = pct;
                                progress(pct, done, total);
                            }
                        }
                    }
                }
            }
        }

        private static FileStream OpenWithRetry(string path)
        {
            Exception last = null;
            for (int i = 0; i < 6; i++)
            {
                try
                {
                    return new FileStream(path, FileMode.Create, FileAccess.Write, FileShare.None);
                }
                catch (IOException ex)
                {
                    last = ex;
                    Thread.Sleep(250);
                }
                catch (UnauthorizedAccessException ex)
                {
                    last = ex;
                    Thread.Sleep(250);
                }
            }
            throw new IOException(
                Program.T("Не удалось записать файл ", "Could not write file ") + path, last);
        }

        private static void WriteUninstallEntry(string dir, string exePath, long installedBytes, string iconPath)
        {
            using (RegistryKey key = Registry.CurrentUser.CreateSubKey(UninstallKey))
            {
                if (key == null) throw new InvalidOperationException("Could not open uninstall registry key.");
                string uninstaller = Path.Combine(dir, "Uninstall.exe");
                key.SetValue("DisplayName", "Aira", RegistryValueKind.String);
                key.SetValue("DisplayVersion", BuildInfo.Version, RegistryValueKind.String);
                key.SetValue("Publisher", "Nicoap", RegistryValueKind.String);
                key.SetValue("DisplayIcon", iconPath + ",0", RegistryValueKind.String);
                key.SetValue("InstallLocation", dir, RegistryValueKind.String);
                key.SetValue("UninstallString", "\"" + uninstaller + "\"", RegistryValueKind.String);
                key.SetValue("QuietUninstallString", "\"" + uninstaller + "\" /silent", RegistryValueKind.String);
                key.SetValue("NoModify", 1, RegistryValueKind.DWord);
                key.SetValue("NoRepair", 1, RegistryValueKind.DWord);
                key.SetValue("EstimatedSize", (int)Math.Min(int.MaxValue, installedBytes / 1024), RegistryValueKind.DWord);
                key.SetValue("InstallDate", DateTime.Now.ToString("yyyyMMdd"), RegistryValueKind.String);
            }
        }

        private static void CreateShortcut(
            string lnkPath, string targetPath, string workingDir, string description, string iconPath)
        {
            Type shellType = Type.GetTypeFromProgID("WScript.Shell");
            if (shellType == null)
                throw new InvalidOperationException("WScript.Shell is not available on this system.");
            object shell = null;
            object shortcut = null;
            try
            {
                shell = Activator.CreateInstance(shellType);
                shortcut = shellType.InvokeMember(
                    "CreateShortcut", BindingFlags.InvokeMethod, null, shell, new object[] { lnkPath });
                Type scType = shortcut.GetType();
                scType.InvokeMember("TargetPath", BindingFlags.SetProperty, null, shortcut, new object[] { targetPath });
                scType.InvokeMember("WorkingDirectory", BindingFlags.SetProperty, null, shortcut, new object[] { workingDir });
                scType.InvokeMember("Description", BindingFlags.SetProperty, null, shortcut, new object[] { description });
                scType.InvokeMember("IconLocation", BindingFlags.SetProperty, null, shortcut, new object[] { iconPath + ",0" });
                scType.InvokeMember("Save", BindingFlags.InvokeMethod, null, shortcut, new object[0]);
            }
            finally
            {
                if (shortcut != null && Marshal.IsComObject(shortcut)) Marshal.FinalReleaseComObject(shortcut);
                if (shell != null && Marshal.IsComObject(shell)) Marshal.FinalReleaseComObject(shell);
            }
            // Tag the shortcut with the process AppUserModelID so Windows maps the running app
            // (taskbar grouping, media flyout / SMTC name and icon) to "Aira" instead of "Unknown app".
            SetShortcutAppId(lnkPath, "Aira.Desktop.Music");
        }

        private const string AppUserModelId = "Aira.Desktop.Music";

        [StructLayout(LayoutKind.Sequential, Pack = 4)]
        private struct PropertyKey
        {
            public Guid fmtid;
            public uint pid;
        }

        [StructLayout(LayoutKind.Sequential)]
        private struct PropVariant
        {
            public ushort vt;
            public ushort reserved1;
            public ushort reserved2;
            public ushort reserved3;
            public IntPtr value;
            public IntPtr value2;
        }

        [ComImport, InterfaceType(ComInterfaceType.InterfaceIsIUnknown), Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99")]
        private interface IPropertyStore
        {
            void GetCount(out uint count);
            void GetAt(uint index, out PropertyKey key);
            void GetValue(ref PropertyKey key, out PropVariant value);
            void SetValue(ref PropertyKey key, ref PropVariant value);
            void Commit();
        }

        [DllImport("shell32.dll", CharSet = CharSet.Unicode, PreserveSig = true)]
        private static extern int SHGetPropertyStoreFromParsingName(
            string path, IntPtr bindCtx, uint flags, ref Guid riid,
            [MarshalAs(UnmanagedType.Interface)] out IPropertyStore store);

        [DllImport("ole32.dll")]
        private static extern int PropVariantClear(ref PropVariant value);

        [DllImport("shell32.dll")]
        private static extern void SHChangeNotify(int eventId, uint flags, IntPtr item1, IntPtr item2);

        private static void SetShortcutAppId(string lnkPath, string appId)
        {
            IPropertyStore store = null;
            try
            {
                Guid iid = new Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99");
                // GPS_READWRITE = 2
                int hr = SHGetPropertyStoreFromParsingName(lnkPath, IntPtr.Zero, 2, ref iid, out store);
                if (hr != 0 || store == null) return;
                PropertyKey key = new PropertyKey();
                key.fmtid = new Guid("9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3");
                key.pid = 5; // PKEY_AppUserModel_ID
                PropVariant pv = new PropVariant();
                pv.vt = 31; // VT_LPWSTR
                pv.value = Marshal.StringToCoTaskMemUni(appId);
                try
                {
                    store.SetValue(ref key, ref pv);
                    store.Commit();
                }
                finally
                {
                    PropVariantClear(ref pv);
                }
            }
            catch { }
            finally
            {
                if (store != null && Marshal.IsComObject(store))
                {
                    try { Marshal.FinalReleaseComObject(store); } catch { }
                }
            }
        }

        private static void TryDeleteFile(string path)
        {
            try
            {
                if (File.Exists(path)) File.Delete(path);
            }
            catch { }
        }

        private static void TryDeleteEmptyDir(string path)
        {
            try
            {
                if (Directory.Exists(path) && Directory.GetFileSystemEntries(path).Length == 0)
                    Directory.Delete(path);
            }
            catch { }
        }

        internal static string FormatMb(long bytes)
        {
            double mb = bytes / (1024.0 * 1024.0);
            return mb >= 100 ? mb.ToString("0", CultureInfo.InvariantCulture) + " " + Program.T("МБ", "MB")
                             : mb.ToString("0.0", CultureInfo.InvariantCulture) + " " + Program.T("МБ", "MB");
        }

        internal static string FormatSize(long bytes)
        {
            double mb = bytes / (1024.0 * 1024.0);
            if (mb >= 1024) return (mb / 1024.0).ToString("0.0", CultureInfo.InvariantCulture) + " " + Program.T("ГБ", "GB");
            return mb.ToString("0", CultureInfo.InvariantCulture) + " " + Program.T("МБ", "MB");
        }
    }

    internal sealed class SetupForm : Form
    {
        private readonly Options options;
        private TextBox dirBox;
        private CheckBox desktopBox;
        private CheckBox launchBox;
        private Button browseBtn;
        private Button installBtn;
        private Button cancelBtn;
        private ProgressBar progress;
        private Label status;
        private Label freeLabel;
        private bool installing;
        public int ExitCode;

        private static readonly Color Accent = Color.FromArgb(108, 74, 182);
        private static readonly Color AccentDark = Color.FromArgb(184, 92, 158);

        public SetupForm(Options opts)
        {
            options = opts;
            BuildUi();
        }

        private string T(string ru, string en)
        {
            return Program.T(ru, en);
        }

        private void BuildUi()
        {
            Text = T("Установка Aira", "Aira Setup");
            ClientSize = new Size(584, 448);
            StartPosition = FormStartPosition.CenterScreen;
            FormBorderStyle = FormBorderStyle.FixedSingle;
            MaximizeBox = false;
            BackColor = Color.FromArgb(250, 248, 252);
            Font = new Font("Segoe UI", 9F);
            AutoScaleMode = AutoScaleMode.Dpi;
            try { Icon = Icon.ExtractAssociatedIcon(Application.ExecutablePath); } catch { }

            Panel header = new Panel();
            header.Location = new Point(0, 0);
            header.Size = new Size(584, 112);
            header.Paint += delegate(object sender, PaintEventArgs e)
            {
                using (LinearGradientBrush brush = new LinearGradientBrush(
                    header.ClientRectangle, Color.FromArgb(78, 52, 134), AccentDark, 25f))
                {
                    e.Graphics.FillRectangle(brush, header.ClientRectangle);
                }
            };
            Controls.Add(header);

            PictureBox iconBox = new PictureBox();
            iconBox.Location = new Point(28, 28);
            iconBox.Size = new Size(56, 56);
            iconBox.SizeMode = PictureBoxSizeMode.Zoom;
            iconBox.BackColor = Color.Transparent;
            try
            {
                Icon ico = Icon.ExtractAssociatedIcon(Application.ExecutablePath);
                if (ico != null) iconBox.Image = ico.ToBitmap();
            }
            catch { }
            header.Controls.Add(iconBox);

            Label title = new Label();
            title.Text = "Aira";
            title.Font = new Font("Segoe UI", 24F, FontStyle.Bold);
            title.ForeColor = Color.White;
            title.BackColor = Color.Transparent;
            title.AutoSize = true;
            title.Location = new Point(98, 20);
            header.Controls.Add(title);

            Label subtitle = new Label();
            subtitle.Text = T("Установка приложения", "Application setup");
            subtitle.Font = new Font("Segoe UI", 10.5F);
            subtitle.ForeColor = Color.FromArgb(236, 226, 248);
            subtitle.BackColor = Color.Transparent;
            subtitle.AutoSize = true;
            subtitle.Location = new Point(101, 62);
            header.Controls.Add(subtitle);

            Label version = new Label();
            version.Text = T("Версия ", "Version ") + BuildInfo.Version;
            version.Font = new Font("Segoe UI", 9F);
            version.ForeColor = Color.FromArgb(226, 214, 242);
            version.BackColor = Color.Transparent;
            version.AutoSize = true;
            version.Anchor = AnchorStyles.Top | AnchorStyles.Right;
            version.Location = new Point(498, 30);
            header.Controls.Add(version);

            Label dirLabel = new Label();
            dirLabel.Text = T("Папка установки", "Install folder");
            dirLabel.Font = new Font("Segoe UI", 9.5F, FontStyle.Bold);
            dirLabel.ForeColor = Color.FromArgb(48, 40, 62);
            dirLabel.AutoSize = true;
            dirLabel.Location = new Point(32, 136);
            Controls.Add(dirLabel);

            dirBox = new TextBox();
            dirBox.Text = string.IsNullOrWhiteSpace(options.InstallDir)
                ? InstallerEngine.DefaultInstallDir()
                : options.InstallDir;
            dirBox.Location = new Point(34, 162);
            dirBox.Size = new Size(424, 29);
            dirBox.Font = new Font("Segoe UI", 9.5F);
            dirBox.TextChanged += delegate { UpdateFreeSpace(); };
            Controls.Add(dirBox);

            browseBtn = new Button();
            browseBtn.Text = T("Обзор...", "Browse...");
            browseBtn.Location = new Point(466, 161);
            browseBtn.Size = new Size(86, 30);
            browseBtn.FlatStyle = FlatStyle.Flat;
            browseBtn.FlatAppearance.BorderColor = Color.FromArgb(208, 198, 222);
            browseBtn.BackColor = Color.White;
            browseBtn.Click += delegate
            {
                using (FolderBrowserDialog dlg = new FolderBrowserDialog())
                {
                    dlg.Description = T("Выберите папку для установки Aira", "Choose the Aira install folder");
                    string current = dirBox.Text.Trim();
                    try
                    {
                        if (Directory.Exists(current)) dlg.SelectedPath = current;
                    }
                    catch { }
                    if (dlg.ShowDialog(this) == DialogResult.OK)
                    {
                        dirBox.Text = Path.Combine(dlg.SelectedPath, "Aira");
                    }
                }
            };
            Controls.Add(browseBtn);

            Label hint = new Label();
            hint.Text = T(
                "Установка для текущего пользователя — права администратора не требуются.\n" +
                "Приложение, ярлыки и деинсталлятор займут около ",
                "Installs for the current user — no administrator rights needed.\n" +
                "The app, shortcuts and uninstaller need about ") +
                InstallerEngine.FormatSize(BuildInfo.InstalledBytes) + ".";
            hint.Font = new Font("Segoe UI", 8.75F);
            hint.ForeColor = Color.FromArgb(110, 100, 126);
            hint.AutoSize = true;
            hint.Location = new Point(34, 200);
            Controls.Add(hint);

            freeLabel = new Label();
            freeLabel.Font = new Font("Segoe UI", 8.75F);
            freeLabel.ForeColor = Color.FromArgb(110, 100, 126);
            freeLabel.AutoSize = true;
            freeLabel.Location = new Point(34, 238);
            Controls.Add(freeLabel);

            desktopBox = new CheckBox();
            desktopBox.Text = T("Создать ярлык на рабочем столе", "Create a desktop shortcut");
            desktopBox.Checked = options.DesktopShortcut;
            desktopBox.AutoSize = true;
            desktopBox.ForeColor = Color.FromArgb(54, 46, 68);
            desktopBox.Location = new Point(34, 272);
            Controls.Add(desktopBox);

            launchBox = new CheckBox();
            launchBox.Text = T("Запустить Aira после установки", "Launch Aira after installation");
            launchBox.Checked = options.Launch;
            launchBox.AutoSize = true;
            launchBox.ForeColor = Color.FromArgb(54, 46, 68);
            launchBox.Location = new Point(34, 298);
            Controls.Add(launchBox);

            status = new Label();
            status.Text = "";
            status.Font = new Font("Segoe UI", 8.75F);
            status.ForeColor = Color.FromArgb(96, 88, 110);
            status.AutoEllipsis = true;
            status.Location = new Point(34, 330);
            status.Size = new Size(516, 18);
            Controls.Add(status);

            progress = new ProgressBar();
            progress.Location = new Point(34, 352);
            progress.Size = new Size(516, 10);
            progress.Style = ProgressBarStyle.Continuous;
            progress.Visible = false;
            Controls.Add(progress);

            installBtn = new Button();
            installBtn.Text = T("Установить", "Install");
            installBtn.Size = new Size(128, 38);
            installBtn.Location = new Point(422, 396);
            installBtn.FlatStyle = FlatStyle.Flat;
            installBtn.FlatAppearance.BorderSize = 0;
            installBtn.BackColor = Accent;
            installBtn.ForeColor = Color.White;
            installBtn.Font = new Font("Segoe UI", 10F, FontStyle.Bold);
            installBtn.Cursor = Cursors.Hand;
            installBtn.Click += OnInstallClick;
            Controls.Add(installBtn);

            cancelBtn = new Button();
            cancelBtn.Text = T("Отмена", "Cancel");
            cancelBtn.Size = new Size(100, 38);
            cancelBtn.Location = new Point(306, 396);
            cancelBtn.FlatStyle = FlatStyle.Flat;
            cancelBtn.FlatAppearance.BorderColor = Color.FromArgb(208, 198, 222);
            cancelBtn.BackColor = Color.White;
            cancelBtn.Click += delegate { Close(); };
            Controls.Add(cancelBtn);

            AcceptButton = installBtn;
            CancelButton = cancelBtn;
            UpdateFreeSpace();
        }

        private void UpdateFreeSpace()
        {
            try
            {
                string path = Environment.ExpandEnvironmentVariables(dirBox.Text.Trim());
                string root = Path.GetPathRoot(Path.GetFullPath(path));
                if (!string.IsNullOrEmpty(root))
                {
                    DriveInfo drive = new DriveInfo(root);
                    if (drive.IsReady)
                    {
                        freeLabel.Text = T("Свободно на диске: ", "Free on disk: ") +
                            InstallerEngine.FormatSize(drive.AvailableFreeSpace);
                        return;
                    }
                }
            }
            catch { }
            freeLabel.Text = "";
        }

        private void OnInstallClick(object sender, EventArgs e)
        {
            if (installing) return;
            string dir = dirBox.Text.Trim();
            if (dir.Length == 0)
            {
                MessageBox.Show(this, T("Укажите папку установки.", "Choose an install folder."),
                    "Aira", MessageBoxButtons.OK, MessageBoxIcon.Warning);
                return;
            }

            Options run = new Options();
            run.InstallDir = dir;
            run.DesktopShortcut = desktopBox.Checked;
            run.StartMenuShortcut = true;
            run.Launch = launchBox.Checked;

            installing = true;
            SetBusy(true);
            progress.Value = 0;
            status.Text = T("Подготовка...", "Preparing...");

            Thread worker = new Thread(delegate()
            {
                try
                {
                    InstallerEngine.Install(run, run.InstallDir, delegate(int pct, string message)
                    {
                        PostUpdate(pct, message);
                    });
                    PostSuccess();
                }
                catch (Exception ex)
                {
                    PostError(ex);
                }
            });
            worker.IsBackground = true;
            worker.Start();
        }

        private void PostUpdate(int pct, string message)
        {
            try
            {
                if (IsDisposed) return;
                BeginInvoke((MethodInvoker)delegate
                {
                    if (IsDisposed) return;
                    progress.Value = Math.Max(0, Math.Min(100, pct));
                    status.Text = message;
                });
            }
            catch { }
        }

        private void PostSuccess()
        {
            try
            {
                if (IsDisposed) return;
                BeginInvoke((MethodInvoker)delegate
                {
                    if (IsDisposed) return;
                    progress.Value = 100;
                    status.Text = T("Установка завершена", "Installation complete");
                    ExitCode = 0;
                    installing = false;
                    Close();
                });
            }
            catch { }
        }

        private void PostError(Exception ex)
        {
            try
            {
                if (IsDisposed) return;
                BeginInvoke((MethodInvoker)delegate
                {
                    if (IsDisposed) return;
                    installing = false;
                    SetBusy(false);
                    progress.Visible = false;
                    status.Text = T("Установка не выполнена", "Installation failed");
                    MessageBox.Show(this, ex.Message, "Aira", MessageBoxButtons.OK, MessageBoxIcon.Error);
                });
            }
            catch { }
        }

        private void SetBusy(bool busy)
        {
            dirBox.Enabled = !busy;
            browseBtn.Enabled = !busy;
            desktopBox.Enabled = !busy;
            launchBox.Enabled = !busy;
            installBtn.Enabled = !busy;
            cancelBtn.Enabled = !busy;
            progress.Visible = busy;
        }

        protected override void OnFormClosing(FormClosingEventArgs e)
        {
            if (installing)
            {
                e.Cancel = true;
                return;
            }
            base.OnFormClosing(e);
        }
    }
}
