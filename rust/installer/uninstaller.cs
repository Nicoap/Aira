// Aira uninstaller. Compiled by build-installer.ps1 with the .NET Framework C# compiler.
// Removes app files, shortcuts and per-user shell integration; user music data is optional.
using System;
using System.Diagnostics;
using System.Drawing;
using System.Globalization;
using System.IO;
using System.Reflection;
using System.Threading;
using System.Windows.Forms;
using Microsoft.Win32;

namespace AiraUninstaller
{
    internal static class Program
    {
        private static readonly bool Ru =
            CultureInfo.CurrentUICulture.Name.StartsWith("ru", StringComparison.OrdinalIgnoreCase);

        private static string T(string ru, string en)
        {
            return Ru ? ru : en;
        }

        private static bool HasFlag(string[] args, string flag)
        {
            foreach (string a in args)
            {
                if (string.Equals(a, flag, StringComparison.OrdinalIgnoreCase)) return true;
            }
            return false;
        }

        [STAThread]
        private static int Main(string[] args)
        {
            bool silent = HasFlag(args, "/silent") || HasFlag(args, "/s");
            bool deleteData = HasFlag(args, "/deletedata");

            string selfPath = Assembly.GetExecutingAssembly().Location;
            string installDir = Path.GetDirectoryName(selfPath);

            if (!silent)
            {
                Application.EnableVisualStyles();
                Application.SetCompatibleTextRenderingDefault(false);
                ConfirmState state = new ConfirmState();
                state.DeleteData = deleteData;
                using (Form form = BuildConfirmationForm(state))
                {
                    Application.Run(form);
                }
                if (!state.Confirmed) return 0;
                deleteData = state.DeleteData;
            }

            try
            {
                RunUninstall(installDir, selfPath, deleteData);
            }
            catch (Exception ex)
            {
                if (!silent)
                {
                    MessageBox.Show(
                        T("Не удалось полностью удалить Aira:\n", "Could not fully remove Aira:\n") + ex.Message,
                        "Aira",
                        MessageBoxButtons.OK,
                        MessageBoxIcon.Warning);
                }
                return 1;
            }

            if (!silent)
            {
                MessageBox.Show(
                    T("Aira удалена с этого компьютера.", "Aira has been removed from this computer."),
                    "Aira",
                    MessageBoxButtons.OK,
                    MessageBoxIcon.Information);
            }
            return 0;
        }

        private sealed class ConfirmState
        {
            public bool DeleteData;
            public bool Confirmed;
        }

        private static Form BuildConfirmationForm(ConfirmState state)
        {
            Form form = new Form();
            form.Text = T("Удаление Aira", "Uninstall Aira");
            form.ClientSize = new Size(460, 230);
            form.StartPosition = FormStartPosition.CenterScreen;
            form.FormBorderStyle = FormBorderStyle.FixedDialog;
            form.MaximizeBox = false;
            form.MinimizeBox = false;
            form.ShowInTaskbar = false;
            form.BackColor = Color.FromArgb(250, 248, 252);
            form.Font = new Font("Segoe UI", 9F);
            form.AutoScaleMode = AutoScaleMode.Dpi;
            try { form.Icon = Icon.ExtractAssociatedIcon(Assembly.GetExecutingAssembly().Location); } catch { }

            Label title = new Label();
            title.Text = T("Удалить Aira?", "Uninstall Aira?");
            title.Font = new Font("Segoe UI", 14F, FontStyle.Bold);
            title.ForeColor = Color.FromArgb(40, 30, 55);
            title.AutoSize = true;
            title.Location = new Point(24, 22);
            form.Controls.Add(title);

            Label body = new Label();
            body.Text = T(
                "Программа, ярлыки и регистрация в системе будут удалены.\nВаша музыкальная библиотека и скачанные файлы не затрагиваются.",
                "The app, shortcuts and system registration will be removed.\nYour music library and downloaded files are left untouched.");
            body.Font = new Font("Segoe UI", 9.5F);
            body.ForeColor = Color.FromArgb(70, 65, 80);
            body.Location = new Point(26, 66);
            body.Size = new Size(408, 46);
            form.Controls.Add(body);

            CheckBox dataBox = new CheckBox();
            dataBox.Text = T("Также удалить настройки, темы и обои", "Also delete settings, themes and wallpapers");
            dataBox.Checked = state.DeleteData;
            dataBox.AutoSize = true;
            dataBox.ForeColor = Color.FromArgb(55, 50, 65);
            dataBox.Location = new Point(26, 126);
            form.Controls.Add(dataBox);

            Button remove = new Button();
            remove.Text = T("Удалить", "Uninstall");
            remove.Size = new Size(118, 34);
            remove.Location = new Point(220, 178);
            remove.FlatStyle = FlatStyle.Flat;
            remove.FlatAppearance.BorderSize = 0;
            remove.BackColor = Color.FromArgb(114, 72, 170);
            remove.ForeColor = Color.White;
            remove.Cursor = Cursors.Hand;
            remove.Click += delegate
            {
                state.DeleteData = dataBox.Checked;
                state.Confirmed = true;
                form.Close();
            };
            form.Controls.Add(remove);

            Button cancel = new Button();
            cancel.Text = T("Отмена", "Cancel");
            cancel.Size = new Size(104, 34);
            cancel.Location = new Point(342, 178);
            cancel.DialogResult = DialogResult.Cancel;
            form.Controls.Add(cancel);
            form.CancelButton = cancel;
            form.AcceptButton = cancel;

            return form;
        }

        private static void RunUninstall(string installDir, string selfPath, bool deleteData)
        {
            // Close a running Aira so its files can be replaced/removed.
            foreach (Process p in Process.GetProcessesByName("aira-desktop"))
            {
                try
                {
                    p.Kill();
                    p.WaitForExit(4000);
                }
                catch { }
            }
            Thread.Sleep(250);

            DeleteKeyTree(@"Software\Microsoft\Windows\CurrentVersion\Uninstall\Aira");
            DeleteKeyTree(@"Software\Classes\AppUserModelId\Aira.Desktop.Music");
            DeleteKeyTree(@"Software\Classes\aira");
            DeleteKeyTree(@"Software\Classes\wavora");
            DeleteRegistryValue(@"Software\Microsoft\Windows\CurrentVersion\Run", "Aira");
            DeleteRegistryValue(
                @"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run", "Aira");

            TryDeleteFile(Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.DesktopDirectory), "Aira.lnk"));
            string programs = Environment.GetFolderPath(Environment.SpecialFolder.Programs);
            TryDeleteFile(Path.Combine(programs, "Aira.lnk"));
            TryDeleteDirectory(Path.Combine(programs, "Aira"), true);

            if (deleteData)
            {
                string local = Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData);
                TryDeleteDirectory(Path.Combine(Path.Combine(local, "Aira"), "rust"), true);
                TryDeleteDirectory(Path.Combine(local, "Aira"), false);
            }

            // Remove everything in the install folder except the running uninstaller.
            if (!string.IsNullOrEmpty(installDir) && Directory.Exists(installDir))
            {
                string selfFull = Path.GetFullPath(selfPath);
                foreach (string file in Directory.GetFiles(installDir))
                {
                    if (string.Equals(Path.GetFullPath(file), selfFull, StringComparison.OrdinalIgnoreCase))
                        continue;
                    TryDeleteFile(file);
                }
                foreach (string dir in Directory.GetDirectories(installDir))
                {
                    TryDeleteDirectory(dir, true);
                }
            }

            // Delete the uninstaller and its now-empty folder after this process exits.
            string exe = Path.GetFullPath(selfPath);
            string cmd =
                "/c ping 127.0.0.1 -n 3 >nul & del /f /q \"" + exe + "\" & rmdir /s /q \"" + installDir + "\"";
            ProcessStartInfo psi = new ProcessStartInfo("cmd.exe", cmd);
            psi.CreateNoWindow = true;
            psi.UseShellExecute = false;
            psi.WorkingDirectory = Path.GetTempPath();
            try { Process.Start(psi); } catch { }
        }

        private static void DeleteKeyTree(string subKey)
        {
            try { Registry.CurrentUser.DeleteSubKeyTree(subKey, false); } catch { }
        }

        private static void DeleteRegistryValue(string subKey, string name)
        {
            try
            {
                using (RegistryKey key = Registry.CurrentUser.OpenSubKey(subKey, true))
                {
                    if (key != null) key.DeleteValue(name, false);
                }
            }
            catch { }
        }

        private static void TryDeleteFile(string path)
        {
            for (int i = 0; i < 4; i++)
            {
                try
                {
                    if (File.Exists(path)) File.Delete(path);
                    return;
                }
                catch
                {
                    Thread.Sleep(150);
                }
            }
        }

        private static void TryDeleteDirectory(string path, bool recursive)
        {
            for (int i = 0; i < 4; i++)
            {
                try
                {
                    if (Directory.Exists(path)) Directory.Delete(path, recursive);
                    return;
                }
                catch
                {
                    Thread.Sleep(150);
                }
            }
        }
    }
}
