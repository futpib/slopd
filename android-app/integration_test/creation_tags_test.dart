import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:integration_test/integration_test.dart';
import 'package:slopd_control/control.dart';
import 'package:slopd_control/dashboard.dart';
import 'package:slopd_control/graveyard_page.dart';

void main() {
  IntegrationTestWidgetsFlutterBinding.ensureInitialized();
  const fixtureText = String.fromEnvironment('SLOPD_FIXTURE');

  testWidgets('creation dialogs apply tags through SSH to slopd', (
    tester,
  ) async {
    final fixture = jsonDecode(fixtureText) as Map<String, dynamic>;
    final profile = Profile(
      name: 'Creation tag test',
      host: fixture['host'] as String,
      port: fixture['port'] as int,
      user: fixture['user'] as String,
      privateKey: fixture['key'] as String,
      executable: fixture['executable'] as String,
      socket: fixture['socket'] as String,
    );
    final ssh = await SshControl.connect(profile, (_, _) async => true);
    final api = ControlConnection(ssh, () async => ssh);

    Future<List<PaneInfo>> panes() async =>
        (jsonDecode((await api.command(['ps', '--json'])).stdout) as List)
            .map((value) => PaneInfo.fromJson(value as Map<String, dynamic>))
            .toList();

    Future<void> waitFor(bool Function(List<PaneInfo>) done) async {
      for (var attempt = 0; attempt < 150; attempt++) {
        await tester.pump(const Duration(milliseconds: 200));
        if (done(await panes())) return;
      }
      fail('Timed out waiting for tagged panes');
    }

    Future<void> enterTags(String value) async {
      await tester.pumpAndSettle();
      final field = find.widgetWithText(
        TextField,
        'Additional tags (one per line)',
      );
      await tester.ensureVisible(field);
      await tester.enterText(field, value);
      FocusManager.instance.primaryFocus?.unfocus();
      await tester.pumpAndSettle();
    }

    Widget dashboard() => MaterialApp(
      home: Dashboard(api: api, name: 'Tag test', connection: 'SSH'),
    );

    try {
      expect(await panes(), isEmpty, reason: 'Use an isolated fixture daemon');
      await tester.pumpWidget(dashboard());
      await tester.pumpAndSettle();
      await tester.tap(
        find.widgetWithText(FloatingActionButton, 'Start agent'),
      );
      await enterTags('project-a\nworker');
      await tester.tap(find.widgetWithText(FilledButton, 'Start'));
      await waitFor(
        (items) => items.length == 1 && items.single.tags.contains('worker'),
      );
      final source = (await panes()).single;
      expect(source.tags, containsAll(['project-a', 'worker']));
      await tester.pumpAndSettle();

      final row = find.ancestor(
        of: find.textContaining('${source.id} ·'),
        matching: find.byType(ListTile),
      );
      await tester.tap(
        find.descendant(
          of: row,
          matching: find.byType(PopupMenuButton<String>),
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.text('Fork'));
      await enterTags('review');
      await tester.tap(find.widgetWithText(FilledButton, 'Fork'));
      await waitFor(
        (items) =>
            items.length == 2 &&
            items.any((pane) => pane.tags.contains('review')),
      );
      final child = (await panes()).singleWhere((pane) => pane.id != source.id);
      expect(child.tags, contains('review'));
      expect(child.tags, isNot(contains('project-a')));

      await api.command(['kill', child.id]);
      await tester.pumpWidget(MaterialApp(home: GraveyardPage(api: api)));
      await tester.pumpAndSettle();
      final grave = find.ancestor(
        of: find.byWidgetPredicate(
          (widget) =>
              widget is SelectableText &&
              (widget.data?.startsWith('${child.id} ·') ?? false),
        ),
        matching: find.byType(Card),
      );
      final revive = find.descendant(
        of: grave,
        matching: find.widgetWithText(FilledButton, 'Revive'),
      );
      for (
        var attempt = 0;
        attempt < 150 && revive.evaluate().isEmpty;
        attempt++
      ) {
        await tester.pump(const Duration(milliseconds: 200));
      }
      await tester.ensureVisible(revive);
      await tester.tap(revive);
      await enterTags('recovered');
      await tester.tap(find.widgetWithText(FilledButton, 'Revive').last);
      await waitFor(
        (items) => items.any((pane) => pane.tags.contains('recovered')),
      );
      final revived = (await panes()).singleWhere(
        (pane) => pane.id != source.id,
      );
      expect(revived.tags, containsAll(['review', 'recovered']));

      await api.command(['backup']);
      await api.command(['kill', revived.id]);
      await tester.pumpWidget(dashboard());
      await tester.pumpAndSettle();
      final menu = find.descendant(
        of: find.byType(AppBar),
        matching: find.byType(PopupMenuButton<String>),
      );
      for (var attempt = 0; attempt < 150; attempt++) {
        if (tester.widget<PopupMenuButton<String>>(menu).enabled) break;
        await tester.pump(const Duration(milliseconds: 200));
      }
      expect(tester.widget<PopupMenuButton<String>>(menu).enabled, isTrue);
      await tester.tap(menu);
      await tester.pumpAndSettle();
      await tester.tap(find.text('Restore checkpoint'));
      await enterTags('restored');
      await tester.tap(find.widgetWithText(FilledButton, 'Restore'));
      await waitFor(
        (items) => items.any((pane) => pane.tags.contains('restored')),
      );
      final restored = (await panes()).singleWhere(
        (pane) => pane.id != source.id,
      );
      expect(restored.tags, containsAll(['review', 'recovered', 'restored']));
      expect(
        (await panes()).singleWhere((pane) => pane.id == source.id).tags,
        source.tags,
      );
    } finally {
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pumpAndSettle();
      for (final pane in await panes()) {
        await api.command(['kill', pane.id]);
      }
      await api.close();
    }
  }, skip: fixtureText.isEmpty);
}
